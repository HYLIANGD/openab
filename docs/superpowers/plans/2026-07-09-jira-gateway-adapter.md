# Jira Gateway Adapter Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Trigger a Claude Code agent from Jira Cloud issue comments (`@openab`/`/openab`) and post the agent's reply back as a Jira comment, with optional agent-controlled issue transitions.

**Architecture:** One new adapter `gateway/src/adapters/jira.rs` in the OpenAB Custom Gateway (Rust/axum), following the existing telegram/wecom adapter pattern. Webhook in → filter → fetch issue via Jira REST v2 → compose prompt → `GatewayEvent` over the existing WS bridge; `GatewayReply` back → parse trailing `[[jira_transition:…]]` → post comment → optional transition. No OpenAB core or schema changes.

**Tech Stack:** Rust, axum 0.8, reqwest (basic auth), serde, wiremock (tests). Spec: `docs/superpowers/specs/2026-07-09-jira-gateway-adapter-design.md`. Repo: `/Users/henry.liang/Documents/openab`, branch `feature/jira-adapter`. The gateway is a standalone crate — run all cargo commands from `gateway/`.

**Conventions to follow (from existing code):**
- Config via `from_reader<F: Fn(&str) -> Option<String>>` so tests never touch process env (see `wecom.rs:19-72`)
- Reuse `super::feishu::DedupeCache` (public, `new(ttl_secs)` / `is_duplicate(id) -> bool`)
- Webhook handlers return `axum::http::StatusCode`, log with `tracing`
- HTTP API tests use `wiremock` with the client's base URL pointed at `MockServer::uri()`

---

### Task 1: JiraConfig + adapter scaffold

**Files:**
- Create: `gateway/src/adapters/jira.rs`
- Modify: `gateway/src/adapters/mod.rs`

- [ ] **Step 1: Register the module**

In `gateway/src/adapters/mod.rs`, add (alphabetical order):

```rust
pub mod jira;
```

- [ ] **Step 2: Write the failing tests**

Create `gateway/src/adapters/jira.rs` containing only the test module for config:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn read_from(map: &HashMap<String, String>) -> impl Fn(&str) -> Option<String> + '_ {
        move |k| map.get(k).cloned()
    }

    #[test]
    fn config_all_present() {
        let m = env(&[
            ("JIRA_BASE_URL", "https://acme.atlassian.net/"),
            ("JIRA_EMAIL", "bot@acme.com"),
            ("JIRA_API_TOKEN", "tok"),
            ("JIRA_WEBHOOK_SECRET", "s3cret"),
            ("JIRA_ALLOWED_PROJECTS", "proj, ops"),
            ("JIRA_TRIGGER_WORDS", "@ClaudeCode,/cc"),
            ("JIRA_BOT_ACCOUNT_ID", "abc123"),
            ("JIRA_DEDUPE_TTL_SECS", "60"),
        ]);
        let c = JiraConfig::from_reader(read_from(&m)).unwrap();
        assert_eq!(c.base_url, "https://acme.atlassian.net"); // trailing slash stripped
        assert_eq!(c.webhook_path, "/webhook/jira"); // default
        assert_eq!(c.allowed_projects, vec!["PROJ", "OPS"]); // uppercased, trimmed
        assert_eq!(c.trigger_words, vec!["@ClaudeCode", "/cc"]);
        assert_eq!(c.bot_account_id.as_deref(), Some("abc123"));
        assert_eq!(c.dedupe_ttl_secs, 60);
    }

    #[test]
    fn config_defaults() {
        let m = env(&[
            ("JIRA_BASE_URL", "https://acme.atlassian.net"),
            ("JIRA_EMAIL", "bot@acme.com"),
            ("JIRA_API_TOKEN", "tok"),
            ("JIRA_WEBHOOK_SECRET", "s3cret"),
        ]);
        let c = JiraConfig::from_reader(read_from(&m)).unwrap();
        assert!(c.allowed_projects.is_empty());
        assert_eq!(c.trigger_words, vec!["@openab", "/openab"]);
        assert_eq!(c.bot_account_id, None);
        assert_eq!(c.dedupe_ttl_secs, 300);
    }

    #[test]
    fn config_disabled_without_base_url() {
        let m = env(&[("JIRA_EMAIL", "bot@acme.com")]);
        assert!(JiraConfig::from_reader(read_from(&m)).is_none());
    }

    #[test]
    fn config_missing_companion_returns_none() {
        // base_url set but api_token missing → None (main.rs turns this into a hard startup error)
        let m = env(&[
            ("JIRA_BASE_URL", "https://acme.atlassian.net"),
            ("JIRA_EMAIL", "bot@acme.com"),
            ("JIRA_WEBHOOK_SECRET", "s3cret"),
        ]);
        assert!(JiraConfig::from_reader(read_from(&m)).is_none());
    }
}
```

- [ ] **Step 3: Run tests to verify they fail**

Run: `cd /Users/henry.liang/Documents/openab/gateway && cargo test jira::`
Expected: COMPILE ERROR — `JiraConfig` not found.

- [ ] **Step 4: Implement JiraConfig + JiraAdapter**

Prepend to `gateway/src/adapters/jira.rs` (above the test module):

```rust
use tracing::{info, warn};

use super::feishu::DedupeCache;

// --- Config ---

pub struct JiraConfig {
    /// e.g. https://acme.atlassian.net (no trailing slash)
    pub base_url: String,
    pub email: String,
    pub api_token: String,
    /// Shared secret checked against the ?token= query param on the webhook URL.
    pub webhook_secret: String,
    pub webhook_path: String,
    /// Uppercased project keys; empty = allow all.
    pub allowed_projects: Vec<String>,
    /// Literal trigger words, matched ASCII-case-insensitively.
    pub trigger_words: Vec<String>,
    /// Enables [~accountid:…] mention triggering and hard loop prevention.
    pub bot_account_id: Option<String>,
    pub dedupe_ttl_secs: u64,
}

impl JiraConfig {
    pub fn from_env() -> Option<Self> {
        Self::from_reader(|k| std::env::var(k).ok())
    }

    /// Build config from an arbitrary string reader. Tests use this with a
    /// HashMap so they don't mutate process-wide environment variables.
    fn from_reader<F: Fn(&str) -> Option<String>>(read: F) -> Option<Self> {
        let base_url = read("JIRA_BASE_URL")?.trim_end_matches('/').to_string();
        let require = |key: &str| {
            let v = read(key);
            if v.is_none() {
                warn!("JIRA_BASE_URL is set but {key} is missing — jira adapter disabled");
            }
            v
        };
        let email = require("JIRA_EMAIL")?;
        let api_token = require("JIRA_API_TOKEN")?;
        let webhook_secret = require("JIRA_WEBHOOK_SECRET")?;
        let webhook_path = read("JIRA_WEBHOOK_PATH").unwrap_or_else(|| "/webhook/jira".into());
        let allowed_projects: Vec<String> = read("JIRA_ALLOWED_PROJECTS")
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_uppercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let trigger_words: Vec<String> = read("JIRA_TRIGGER_WORDS")
            .unwrap_or_else(|| "@openab,/openab".into())
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if trigger_words.is_empty() {
            warn!("JIRA_TRIGGER_WORDS resolved to an empty list — jira adapter disabled");
            return None;
        }
        let bot_account_id = read("JIRA_BOT_ACCOUNT_ID");
        let dedupe_ttl_secs = read("JIRA_DEDUPE_TTL_SECS")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(300);

        info!(
            base_url = %base_url,
            allowed_projects = ?allowed_projects,
            trigger_words = ?trigger_words,
            "jira adapter configured"
        );
        Some(Self {
            base_url,
            email,
            api_token,
            webhook_secret,
            webhook_path,
            allowed_projects,
            trigger_words,
            bot_account_id,
            dedupe_ttl_secs,
        })
    }
}

pub struct JiraAdapter {
    pub config: JiraConfig,
    pub dedupe: DedupeCache,
}

impl JiraAdapter {
    pub fn new(config: JiraConfig) -> Self {
        let dedupe = DedupeCache::new(config.dedupe_ttl_secs);
        Self { config, dedupe }
    }
}
```

- [ ] **Step 5: Run tests to verify they pass**

Run: `cargo test jira::`
Expected: 4 passed. (`warn!`/`info!` in tests without a subscriber is fine — no-op.)

- [ ] **Step 6: Commit**

```bash
git add gateway/src/adapters/mod.rs gateway/src/adapters/jira.rs
git commit -m "feat(gateway): add jira adapter config scaffold"
```

---

### Task 2: Trigger detection + transition directive parsing (pure functions)

**Files:**
- Modify: `gateway/src/adapters/jira.rs`

- [ ] **Step 1: Write the failing tests**

Add inside `mod tests`:

```rust
    fn words(ws: &[&str]) -> Vec<String> {
        ws.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn trigger_literal_case_insensitive() {
        let w = words(&["@openab", "/openab"]);
        assert!(is_triggered("hey @OpenAB please fix", &w, None));
        assert!(is_triggered("/openab analyze this", &w, None));
        assert!(!is_triggered("openab without at-sign", &w, None));
        assert!(!is_triggered("unrelated comment", &w, None));
    }

    #[test]
    fn trigger_real_mention_when_bot_id_set() {
        let w = words(&["@openab"]);
        let body = "[~accountid:abc-123] please review";
        assert!(is_triggered(body, &w, Some("abc-123")));
        assert!(!is_triggered(body, &w, Some("other-id")));
        assert!(!is_triggered(body, &w, None));
    }

    #[test]
    fn trigger_survives_non_ascii_text() {
        let w = words(&["@openab"]);
        assert!(is_triggered("請幫忙 @openab 分析這個問題", &w, None));
    }

    #[test]
    fn strip_removes_triggers_and_mention() {
        let w = words(&["@openab", "/openab"]);
        assert_eq!(
            strip_triggers("@OpenAB fix the login bug", &w, None),
            "fix the login bug"
        );
        assert_eq!(
            strip_triggers("[~accountid:abc-123] fix it", &w, Some("abc-123")),
            "fix it"
        );
        // non-ASCII around the trigger must not panic or corrupt text
        assert_eq!(strip_triggers("請 @openab 修正", &w, None), "請  修正".trim());
    }

    #[test]
    fn extract_transition_trailing_line() {
        let (text, t) = extract_transition("All done.\n\n[[jira_transition:In Progress]]");
        assert_eq!(text, "All done.");
        assert_eq!(t.as_deref(), Some("In Progress"));
    }

    #[test]
    fn extract_transition_absent() {
        let (text, t) = extract_transition("Just a reply, no directive.");
        assert_eq!(text, "Just a reply, no directive.");
        assert_eq!(t, None);
    }

    #[test]
    fn extract_transition_multiple_last_wins() {
        let (text, t) =
            extract_transition("[[jira_transition:Review]]\nbody\n[[jira_transition:Done]]");
        assert_eq!(text, "body");
        assert_eq!(t.as_deref(), Some("Done"));
    }

    #[test]
    fn extract_transition_unclosed_is_preserved() {
        let (text, t) = extract_transition("oops [[jira_transition:Done");
        assert_eq!(text, "oops [[jira_transition:Done");
        assert_eq!(t, None);
    }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test jira::`
Expected: COMPILE ERROR — `is_triggered`, `strip_triggers`, `extract_transition` not found.

- [ ] **Step 3: Implement the functions**

Add above the test module:

```rust
// --- Trigger detection ---

/// Byte-wise ASCII-case-insensitive substring search. Needles are ASCII
/// (trigger words / [~accountid:…]); ASCII bytes never appear inside UTF-8
/// continuation bytes, so returned byte offsets are always char boundaries.
fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    (0..=h.len() - n.len()).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

fn mention_needle(bot_account_id: &str) -> String {
    format!("[~accountid:{bot_account_id}]")
}

/// True when the comment body contains any trigger word (ASCII-CI literal
/// match) or, when configured, a real Jira mention of the bot account.
pub fn is_triggered(body: &str, trigger_words: &[String], bot_account_id: Option<&str>) -> bool {
    if trigger_words.iter().any(|w| find_ci(body, w).is_some()) {
        return true;
    }
    bot_account_id
        .map(|id| find_ci(body, &mention_needle(id)).is_some())
        .unwrap_or(false)
}

/// Remove every trigger word and bot mention from the instruction text.
pub fn strip_triggers(body: &str, trigger_words: &[String], bot_account_id: Option<&str>) -> String {
    let mut out = body.to_string();
    let mut needles: Vec<String> = trigger_words.to_vec();
    if let Some(id) = bot_account_id {
        needles.push(mention_needle(id));
    }
    for needle in &needles {
        while let Some(pos) = find_ci(&out, needle) {
            out.replace_range(pos..pos + needle.len(), "");
        }
    }
    out.trim().to_string()
}

// --- Transition directive ---

const TRANSITION_DIRECTIVE: &str = "[[jira_transition:";

/// Strip every `[[jira_transition:<name>]]` from the reply text.
/// Returns (stripped text, last transition name). The directive lives at the
/// END of agent output because OpenAB core strips leading [[key:value]]
/// directive headers before they reach the gateway.
pub fn extract_transition(text: &str) -> (String, Option<String>) {
    let mut out = text.to_string();
    let mut name: Option<String> = None;
    while let Some(start) = out.find(TRANSITION_DIRECTIVE) {
        let after = start + TRANSITION_DIRECTIVE.len();
        let Some(rel_end) = out[after..].find("]]") else {
            break; // unclosed — preserve as content
        };
        let value = out[after..after + rel_end].trim().to_string();
        if !value.is_empty() {
            name = Some(value);
        }
        out.replace_range(start..after + rel_end + 2, "");
    }
    (out.trim().to_string(), name)
}
```

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test jira::`
Expected: 12 passed.

- [ ] **Step 5: Commit**

```bash
git add gateway/src/adapters/jira.rs
git commit -m "feat(gateway): jira trigger detection and transition directive parsing"
```

---

### Task 3: Jira REST v2 client

**Files:**
- Modify: `gateway/src/adapters/jira.rs`

REST **v2** on purpose: `add_comment` takes a plain string body (Jira renders it as wiki markup), avoiding v3's ADF JSON.

- [ ] **Step 1: Write the failing tests**

Add inside `mod tests` (wiremock is already a dev-dependency):

```rust
    use wiremock::matchers::{body_json, header_exists, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn jira_client(server: &MockServer) -> JiraClient {
        JiraClient::new(server.uri(), "bot@acme.com".into(), "tok".into())
    }

    #[tokio::test]
    async fn get_issue_fetches_and_parses() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1"))
            .and(query_param("fields", "summary,description,status,comment,attachment"))
            .and(header_exists("authorization"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {
                    "summary": "Login broken",
                    "description": "Steps: ...",
                    "status": {"name": "To Do"},
                    "comment": {"comments": [
                        {"id": "100", "author": {"accountId": "u1", "displayName": "Alice"},
                         "body": "any ideas?", "created": "2026-07-09T01:00:00.000+0000"}
                    ]},
                    "attachment": [
                        {"filename": "log.txt", "mimeType": "text/plain", "size": 123,
                         "content": "https://acme.atlassian.net/rest/api/2/attachment/content/9"}
                    ]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let issue = jira_client(&server)
            .get_issue(&reqwest::Client::new(), "PROJ-1")
            .await
            .unwrap();
        assert_eq!(issue.key, "PROJ-1");
        assert_eq!(issue.fields.summary, "Login broken");
        assert_eq!(issue.fields.status.as_ref().unwrap().name, "To Do");
        assert_eq!(issue.fields.comment.as_ref().unwrap().comments.len(), 1);
        assert_eq!(issue.fields.attachment[0].filename, "log.txt");
    }

    #[tokio::test]
    async fn get_issue_http_error_is_err() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        assert!(jira_client(&server)
            .get_issue(&reqwest::Client::new(), "PROJ-404")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn add_comment_posts_plain_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .and(body_json(serde_json::json!({"body": "h1. Done\nFixed it."})))
            .respond_with(ResponseTemplate::new(201).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        jira_client(&server)
            .add_comment(&reqwest::Client::new(), "PROJ-1", "h1. Done\nFixed it.")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn transition_matches_name_case_insensitively() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transitions": [
                    {"id": "11", "name": "To Do"},
                    {"id": "21", "name": "In Progress"}
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/transitions"))
            .and(body_json(serde_json::json!({"transition": {"id": "21"}})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let outcome = jira_client(&server)
            .transition_issue(&reqwest::Client::new(), "PROJ-1", "in progress")
            .await
            .unwrap();
        assert!(matches!(outcome, TransitionOutcome::Applied));
    }

    #[tokio::test]
    async fn transition_not_found_returns_available_names() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transitions": [{"id": "11", "name": "To Do"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let outcome = jira_client(&server)
            .transition_issue(&reqwest::Client::new(), "PROJ-1", "Ship It")
            .await
            .unwrap();
        match outcome {
            TransitionOutcome::NotFound(names) => assert_eq!(names, vec!["To Do"]),
            _ => panic!("expected NotFound"),
        }
    }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test jira::`
Expected: COMPILE ERROR — `JiraClient` not found.

- [ ] **Step 3: Implement JiraClient and API types**

Add above the test module (needs `use serde::Deserialize;` at the top of the file):

```rust
// --- Jira REST v2 client ---

pub struct JiraClient {
    pub base_url: String,
    email: String,
    api_token: String,
}

#[derive(Debug, Deserialize)]
pub struct JiraIssue {
    pub key: String,
    pub fields: JiraIssueFields,
}

#[derive(Debug, Deserialize)]
pub struct JiraIssueFields {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub status: Option<JiraStatus>,
    #[serde(default)]
    pub comment: Option<JiraCommentPage>,
    #[serde(default)]
    pub attachment: Vec<JiraAttachment>,
}

#[derive(Debug, Deserialize)]
pub struct JiraStatus {
    pub name: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct JiraCommentPage {
    #[serde(default)]
    pub comments: Vec<JiraComment>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct JiraComment {
    pub id: String,
    #[serde(default)]
    pub author: Option<JiraUser>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub created: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct JiraUser {
    #[serde(rename = "accountId", default)]
    pub account_id: Option<String>,
    #[serde(rename = "displayName", default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct JiraAttachment {
    #[serde(default)]
    pub filename: String,
    #[serde(rename = "mimeType", default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    /// Attachment download URL.
    #[serde(default)]
    pub content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JiraTransitionsPage {
    #[serde(default)]
    transitions: Vec<JiraTransition>,
}

#[derive(Debug, Deserialize)]
struct JiraTransition {
    id: String,
    name: String,
}

pub enum TransitionOutcome {
    Applied,
    /// Requested name matched nothing; carries the available transition names.
    NotFound(Vec<String>),
}

impl JiraClient {
    pub fn new(base_url: String, email: String, api_token: String) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            email,
            api_token,
        }
    }

    fn get(&self, client: &reqwest::Client, url: &str) -> reqwest::RequestBuilder {
        client.get(url).basic_auth(&self.email, Some(&self.api_token))
    }

    fn post(&self, client: &reqwest::Client, url: &str) -> reqwest::RequestBuilder {
        client.post(url).basic_auth(&self.email, Some(&self.api_token))
    }

    pub async fn get_issue(&self, client: &reqwest::Client, key: &str) -> anyhow::Result<JiraIssue> {
        let url = format!(
            "{}/rest/api/2/issue/{key}?fields=summary,description,status,comment,attachment",
            self.base_url
        );
        let resp = self.get(client, &url).send().await?;
        anyhow::ensure!(resp.status().is_success(), "get_issue {key}: HTTP {}", resp.status());
        Ok(resp.json().await?)
    }

    pub async fn add_comment(
        &self,
        client: &reqwest::Client,
        key: &str,
        body: &str,
    ) -> anyhow::Result<()> {
        let url = format!("{}/rest/api/2/issue/{key}/comment", self.base_url);
        let resp = self
            .post(client, &url)
            .json(&serde_json::json!({ "body": body }))
            .send()
            .await?;
        anyhow::ensure!(resp.status().is_success(), "add_comment {key}: HTTP {}", resp.status());
        Ok(())
    }

    pub async fn transition_issue(
        &self,
        client: &reqwest::Client,
        key: &str,
        name: &str,
    ) -> anyhow::Result<TransitionOutcome> {
        let url = format!("{}/rest/api/2/issue/{key}/transitions", self.base_url);
        let resp = self.get(client, &url).send().await?;
        anyhow::ensure!(resp.status().is_success(), "get transitions {key}: HTTP {}", resp.status());
        let page: JiraTransitionsPage = resp.json().await?;
        let Some(t) = page
            .transitions
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
        else {
            return Ok(TransitionOutcome::NotFound(
                page.transitions.into_iter().map(|t| t.name).collect(),
            ));
        };
        let resp = self
            .post(client, &url)
            .json(&serde_json::json!({ "transition": { "id": t.id } }))
            .send()
            .await?;
        anyhow::ensure!(resp.status().is_success(), "transition {key}: HTTP {}", resp.status());
        Ok(TransitionOutcome::Applied)
    }
}
```

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test jira::`
Expected: 17 passed.

- [ ] **Step 5: Commit**

```bash
git add gateway/src/adapters/jira.rs
git commit -m "feat(gateway): jira REST v2 client (get issue, comment, transition)"
```

---

### Task 4: Prompt composition

**Files:**
- Modify: `gateway/src/adapters/jira.rs`

- [ ] **Step 1: Write the failing tests**

Add inside `mod tests`:

```rust
    fn sample_issue() -> JiraIssue {
        serde_json::from_value(serde_json::json!({
            "key": "PROJ-1",
            "fields": {
                "summary": "Login broken",
                "description": "Users cannot log in since v2.3.",
                "status": {"name": "To Do"},
                "comment": {"comments": [
                    {"id": "100", "author": {"displayName": "Alice"},
                     "body": "Reproduced on staging.", "created": "2026-07-09T01:00:00.000+0000"},
                    {"id": "101", "author": {"displayName": "Henry"},
                     "body": "@openab please investigate", "created": "2026-07-09T02:00:00.000+0000"}
                ]},
                "attachment": [
                    {"filename": "trace.log", "mimeType": "text/plain", "size": 2048,
                     "content": "https://acme.atlassian.net/rest/api/2/attachment/content/9"}
                ]
            }
        }))
        .unwrap()
    }

    #[test]
    fn prompt_contains_context_and_rules() {
        let issue = sample_issue();
        let trigger = TriggerInfo {
            comment_id: "101",
            author: "Henry",
            created: "2026-07-09T02:00:00.000+0000",
            instruction: "please investigate",
        };
        let p = compose_prompt(&issue, "PROJ", &trigger);
        assert!(p.contains("Jira issue PROJ-1 in project PROJ"));
        assert!(p.contains("Title: Login broken"));
        assert!(p.contains("Status: To Do"));
        assert!(p.contains("Users cannot log in since v2.3."));
        assert!(p.contains("Reproduced on staging."));
        // the trigger comment must NOT be duplicated in the comment history
        assert!(!p.contains("@openab please investigate"));
        assert!(p.contains("trace.log (text/plain, 2048 bytes)"));
        assert!(p.contains("please investigate"));
        assert!(p.contains("Jira wiki markup"));
        assert!(p.contains("[[jira_transition:<transition name>]]"));
    }

    #[test]
    fn prompt_handles_empty_sections() {
        let issue: JiraIssue = serde_json::from_value(serde_json::json!({
            "key": "PROJ-2",
            "fields": {"summary": "Bare issue"}
        }))
        .unwrap();
        let trigger = TriggerInfo {
            comment_id: "1",
            author: "Henry",
            created: "?",
            instruction: "do the thing",
        };
        let p = compose_prompt(&issue, "PROJ", &trigger);
        assert!(p.contains("(none)"));
        assert!(p.contains("do the thing"));
    }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test jira::`
Expected: COMPILE ERROR — `TriggerInfo` / `compose_prompt` not found.

- [ ] **Step 3: Implement compose_prompt**

Add above the test module:

```rust
// --- Prompt composition ---

pub struct TriggerInfo<'a> {
    pub comment_id: &'a str,
    pub author: &'a str,
    pub created: &'a str,
    /// Trigger words already stripped via strip_triggers().
    pub instruction: &'a str,
}

/// Stateless full-context prompt: every trigger re-sends the whole issue so
/// the flow survives gateway restarts and OAB session eviction.
pub fn compose_prompt(issue: &JiraIssue, project_key: &str, trigger: &TriggerInfo) -> String {
    use std::fmt::Write;
    let f = &issue.fields;
    let mut p = String::new();
    let _ = writeln!(p, "You are handling Jira issue {} in project {}.\n", issue.key, project_key);

    let _ = writeln!(p, "# Issue");
    let _ = writeln!(p, "Title: {}", f.summary);
    if let Some(ref s) = f.status {
        let _ = writeln!(p, "Status: {}", s.name);
    }
    let _ = writeln!(p, "Description:");
    let _ = writeln!(p, "{}\n", f.description.as_deref().unwrap_or("(none)"));

    let _ = writeln!(p, "# Comments (oldest first)");
    let comments: Vec<&JiraComment> = f
        .comment
        .as_ref()
        .map(|c| c.comments.iter().filter(|c| c.id != trigger.comment_id).collect())
        .unwrap_or_default();
    if comments.is_empty() {
        let _ = writeln!(p, "(none)");
    }
    for c in comments {
        let author = c
            .author
            .as_ref()
            .and_then(|a| a.display_name.as_deref())
            .unwrap_or("unknown");
        let _ = writeln!(p, "[{} @ {}]", author, c.created.as_deref().unwrap_or("?"));
        let _ = writeln!(p, "{}\n", c.body.as_deref().unwrap_or(""));
    }

    let _ = writeln!(p, "# Attachments");
    if f.attachment.is_empty() {
        let _ = writeln!(p, "(none)");
    }
    for a in &f.attachment {
        let _ = writeln!(
            p,
            "- {} ({}, {} bytes) — {}",
            a.filename,
            a.mime_type.as_deref().unwrap_or("unknown"),
            a.size.unwrap_or(0),
            a.content.as_deref().unwrap_or("no url")
        );
    }

    let _ = writeln!(p, "\n# Instruction (this comment triggered you)");
    let _ = writeln!(p, "[{} @ {}]", trigger.author, trigger.created);
    let _ = writeln!(p, "{}", trigger.instruction);

    let _ = writeln!(p, "\n# Reply rules");
    let _ = writeln!(p, "- Write your reply in Jira wiki markup (it will be posted as an issue comment).");
    let _ = writeln!(p, "- To transition the issue, put [[jira_transition:<transition name>]] alone on the final line of your reply. Omit it to leave the status unchanged.");
    p
}
```

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test jira::`
Expected: 19 passed.

- [ ] **Step 5: Commit**

```bash
git add gateway/src/adapters/jira.rs
git commit -m "feat(gateway): jira prompt composition"
```

---

### Task 5: Webhook handler + background dispatch

**Files:**
- Modify: `gateway/src/adapters/jira.rs`

The axum handler does auth + filtering and returns 200 immediately; issue fetch and event dispatch run in a spawned task (`process_trigger`), which is tested directly with wiremock + a broadcast receiver.

- [ ] **Step 1: Write the failing tests**

Add inside `mod tests`:

```rust
    fn test_config(server_uri: &str, bot_id: Option<&str>) -> JiraConfig {
        JiraConfig {
            base_url: server_uri.trim_end_matches('/').to_string(),
            email: "bot@acme.com".into(),
            api_token: "tok".into(),
            webhook_secret: "s3cret".into(),
            webhook_path: "/webhook/jira".into(),
            allowed_projects: vec![],
            trigger_words: vec!["@openab".into(), "/openab".into()],
            bot_account_id: bot_id.map(|s| s.to_string()),
            dedupe_ttl_secs: 300,
        }
    }

    fn trigger_comment(id: &str, author_id: &str, body: &str) -> JiraComment {
        JiraComment {
            id: id.into(),
            author: Some(JiraUser {
                account_id: Some(author_id.into()),
                display_name: Some("Henry".into()),
            }),
            body: Some(body.into()),
            created: Some("2026-07-09T02:00:00.000+0000".into()),
        }
    }

    #[test]
    fn should_dispatch_filters() {
        let adapter = JiraAdapter::new(test_config("https://x", Some("bot-1")));
        let c = trigger_comment("101", "u1", "@openab go");
        // happy path
        assert!(should_dispatch(&adapter, "PROJ", &c).is_some());
        // dedupe: same comment id again → dropped
        assert!(should_dispatch(&adapter, "PROJ", &c).is_none());
        // bot's own comment → dropped
        let own = trigger_comment("102", "bot-1", "@openab echo");
        assert!(should_dispatch(&adapter, "PROJ", &own).is_none());
        // no trigger word → dropped
        let plain = trigger_comment("103", "u1", "just chatting");
        assert!(should_dispatch(&adapter, "PROJ", &plain).is_none());
    }

    #[test]
    fn should_dispatch_project_allowlist() {
        let mut cfg = test_config("https://x", None);
        cfg.allowed_projects = vec!["OPS".into()];
        let adapter = JiraAdapter::new(cfg);
        let c = trigger_comment("201", "u1", "@openab go");
        assert!(should_dispatch(&adapter, "PROJ", &c).is_none());
        let c2 = trigger_comment("202", "u1", "@openab go");
        assert!(should_dispatch(&adapter, "ops", &c2).is_some()); // case-insensitive
    }

    #[tokio::test]
    async fn process_trigger_fetches_issue_and_emits_event() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "PROJ-1",
                "fields": {"summary": "Login broken", "status": {"name": "To Do"}}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let adapter = JiraAdapter::new(test_config(&server.uri(), None));
        let (tx, mut rx) = tokio::sync::broadcast::channel::<String>(8);
        let c = trigger_comment("101", "u1", "@openab please investigate");

        process_trigger(&adapter, &reqwest::Client::new(), &tx, "PROJ-1", "PROJ", &c).await;

        let json = rx.try_recv().expect("event should be emitted");
        let event: GatewayEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(event.platform, "jira");
        assert_eq!(event.channel.id, "PROJ");
        assert_eq!(event.channel.thread_id.as_deref(), Some("PROJ-1"));
        assert_eq!(event.message_id, "101");
        assert_eq!(event.sender.id, "u1");
        assert!(event.content.text.contains("Title: Login broken"));
        assert!(event.content.text.contains("please investigate"));
        assert!(!event.content.text.contains("@openab")); // trigger word stripped
    }

    #[tokio::test]
    async fn process_trigger_drops_event_when_fetch_fails() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let adapter = JiraAdapter::new(test_config(&server.uri(), None));
        let (tx, mut rx) = tokio::sync::broadcast::channel::<String>(8);
        let c = trigger_comment("101", "u1", "@openab go");

        process_trigger(&adapter, &reqwest::Client::new(), &tx, "PROJ-1", "PROJ", &c).await;

        assert!(rx.try_recv().is_err(), "no event on fetch failure");
    }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test jira::`
Expected: COMPILE ERROR — `should_dispatch` / `process_trigger` not found.

- [ ] **Step 3: Implement the filter, dispatcher, and axum handler**

Add above the test module. Extend the `use` block at the top of the file to:

```rust
use axum::extract::{Query, State};
use serde::Deserialize;
use std::sync::Arc;
use tracing::{error, info, warn};

use crate::schema::{ChannelInfo, GatewayEvent, GatewayReply, SenderInfo};
use super::feishu::DedupeCache;
```

Then:

```rust
// --- Webhook ---

#[derive(Debug, Deserialize)]
pub struct JiraWebhookPayload {
    #[serde(rename = "webhookEvent")]
    pub webhook_event: String,
    pub comment: Option<JiraComment>,
    pub issue: Option<JiraWebhookIssue>,
}

#[derive(Debug, Deserialize)]
pub struct JiraWebhookIssue {
    pub key: String,
    #[serde(default)]
    pub fields: Option<JiraWebhookIssueFields>,
}

#[derive(Debug, Deserialize)]
pub struct JiraWebhookIssueFields {
    #[serde(default)]
    pub project: Option<JiraProject>,
}

#[derive(Debug, Deserialize)]
pub struct JiraProject {
    pub key: String,
}

#[derive(Debug, Deserialize)]
pub struct WebhookQuery {
    pub token: Option<String>,
}

/// All drop-filters in one place. Returns Some(()) when the comment should be
/// dispatched. Mutates the dedupe cache (a passing comment id is recorded).
fn should_dispatch(adapter: &JiraAdapter, project_key: &str, comment: &JiraComment) -> Option<()> {
    let cfg = &adapter.config;
    if !cfg.allowed_projects.is_empty()
        && !cfg.allowed_projects.contains(&project_key.to_uppercase())
    {
        info!(project = %project_key, "jira: project not in allowlist, dropping");
        return None;
    }
    let author_id = comment.author.as_ref().and_then(|a| a.account_id.as_deref());
    if cfg.bot_account_id.is_some() && author_id == cfg.bot_account_id.as_deref() {
        // Loop prevention: our own comments also fire comment_created webhooks.
        return None;
    }
    let body = comment.body.as_deref().unwrap_or("");
    if !is_triggered(body, &cfg.trigger_words, cfg.bot_account_id.as_deref()) {
        return None;
    }
    if adapter.dedupe.is_duplicate(&comment.id) {
        info!(comment_id = %comment.id, "jira: duplicate webhook delivery, dropping");
        return None;
    }
    Some(())
}

pub async fn webhook(
    State(state): State<Arc<crate::AppState>>,
    Query(q): Query<WebhookQuery>,
    body: String,
) -> axum::http::StatusCode {
    let Some(ref adapter) = state.jira else {
        return axum::http::StatusCode::OK;
    };
    if q.token.as_deref() != Some(adapter.config.webhook_secret.as_str()) {
        warn!("jira webhook rejected: invalid or missing ?token=");
        return axum::http::StatusCode::UNAUTHORIZED;
    }
    // Never make Jira retry: malformed/uninteresting payloads all get 200.
    let payload: JiraWebhookPayload = match serde_json::from_str(&body) {
        Ok(p) => p,
        Err(e) => {
            warn!(err = %e, "jira webhook: malformed payload");
            return axum::http::StatusCode::OK;
        }
    };
    if payload.webhook_event != "comment_created" {
        return axum::http::StatusCode::OK;
    }
    let (Some(comment), Some(issue)) = (payload.comment, payload.issue) else {
        return axum::http::StatusCode::OK;
    };
    let project_key = issue
        .fields
        .and_then(|f| f.project)
        .map(|p| p.key)
        // Fallback: derive from the issue key ("PROJ-123" → "PROJ").
        .unwrap_or_else(|| issue.key.split('-').next().unwrap_or_default().to_string());
    if should_dispatch(adapter, &project_key, &comment).is_none() {
        return axum::http::StatusCode::OK;
    }

    // Ack fast; fetch + prompt composition run post-ack (Jira webhooks time out).
    let state2 = state.clone();
    let issue_key = issue.key;
    tokio::spawn(async move {
        let Some(ref adapter) = state2.jira else { return };
        process_trigger(adapter, &state2.client, &state2.event_tx, &issue_key, &project_key, &comment)
            .await;
    });
    axum::http::StatusCode::OK
}

/// Fetch the full issue, compose the prompt, and emit a GatewayEvent.
async fn process_trigger(
    adapter: &JiraAdapter,
    http: &reqwest::Client,
    event_tx: &tokio::sync::broadcast::Sender<String>,
    issue_key: &str,
    project_key: &str,
    comment: &JiraComment,
) {
    let client = JiraClient::new(
        adapter.config.base_url.clone(),
        adapter.config.email.clone(),
        adapter.config.api_token.clone(),
    );
    let issue = match client.get_issue(http, issue_key).await {
        Ok(i) => i,
        Err(e) => {
            error!(issue = %issue_key, err = %e, "jira: get_issue failed, dropping event");
            return;
        }
    };
    let instruction = strip_triggers(
        comment.body.as_deref().unwrap_or(""),
        &adapter.config.trigger_words,
        adapter.config.bot_account_id.as_deref(),
    );
    let author = comment.author.as_ref();
    let display_name = author
        .and_then(|a| a.display_name.clone())
        .unwrap_or_else(|| "unknown".into());
    let trigger = TriggerInfo {
        comment_id: &comment.id,
        author: &display_name,
        created: comment.created.as_deref().unwrap_or("?"),
        instruction: &instruction,
    };
    let prompt = compose_prompt(&issue, project_key, &trigger);

    let event = GatewayEvent::new(
        "jira",
        ChannelInfo {
            id: project_key.to_string(),
            channel_type: "issue".into(),
            thread_id: Some(issue_key.to_string()),
        },
        SenderInfo {
            id: author.and_then(|a| a.account_id.clone()).unwrap_or_default(),
            name: display_name.clone(),
            display_name,
            is_bot: false,
        },
        &prompt,
        &comment.id,
        Vec::new(),
    );
    info!(issue = %issue_key, comment = %comment.id, "jira → gateway");
    let _ = event_tx.send(serde_json::to_string(&event).unwrap());
}
```

Note: `process_trigger` constructs its `JiraClient` from config on each call — it's a stateless struct of three Strings; no caching needed (YAGNI).

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test jira::`
Expected: 23 passed. (`webhook` itself is a thin shell over tested parts; it gets compile coverage here and E2E coverage in Task 8.)

- [ ] **Step 5: Commit**

```bash
git add gateway/src/adapters/jira.rs
git commit -m "feat(gateway): jira webhook handler with post-ack dispatch"
```

---

### Task 6: Reply handling (comment + transition)

**Files:**
- Modify: `gateway/src/adapters/jira.rs`

- [ ] **Step 1: Write the failing tests**

Add inside `mod tests`:

```rust
    fn jira_reply(issue_key: Option<&str>, text: &str) -> GatewayReply {
        GatewayReply {
            schema: "openab.gateway.reply.v1".into(),
            reply_to: "evt_1".into(),
            platform: "jira".into(),
            channel: crate::schema::ReplyChannel {
                id: "PROJ".into(),
                thread_id: issue_key.map(|s| s.to_string()),
            },
            content: crate::schema::Content {
                content_type: "text".into(),
                text: text.into(),
                attachments: Vec::new(),
            },
            command: None,
            request_id: None,
            quote_message_id: None,
        }
    }

    #[tokio::test]
    async fn reply_posts_comment_and_transitions() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .and(body_json(serde_json::json!({"body": "Fixed. See PR #12."})))
            .respond_with(ResponseTemplate::new(201).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transitions": [{"id": "31", "name": "In Review"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/transitions"))
            .and(body_json(serde_json::json!({"transition": {"id": "31"}})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let adapter = JiraAdapter::new(test_config(&server.uri(), None));
        let reply = jira_reply(Some("PROJ-1"), "Fixed. See PR #12.\n\n[[jira_transition:In Review]]");
        handle_reply(&reply, &adapter, &reqwest::Client::new()).await;
    }

    #[tokio::test]
    async fn reply_without_directive_only_comments() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(201).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let adapter = JiraAdapter::new(test_config(&server.uri(), None));
        handle_reply(&jira_reply(Some("PROJ-1"), "Analysis attached."), &adapter, &reqwest::Client::new()).await;
    }

    #[tokio::test]
    async fn reply_comment_failure_retries_once_then_skips_transition() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(500))
            .expect(2) // initial + one retry
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0) // comment failed → no transition attempt
            .mount(&server)
            .await;

        let adapter = JiraAdapter::new(test_config(&server.uri(), None));
        let reply = jira_reply(Some("PROJ-1"), "text\n[[jira_transition:Done]]");
        handle_reply(&reply, &adapter, &reqwest::Client::new()).await;
    }

    #[tokio::test]
    async fn reply_unknown_transition_posts_followup() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(201).set_body_string("{}"))
            .expect(2) // agent reply + "not found" follow-up
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transitions": [{"id": "11", "name": "To Do"}]
            })))
            .mount(&server)
            .await;

        let adapter = JiraAdapter::new(test_config(&server.uri(), None));
        let reply = jira_reply(Some("PROJ-1"), "done\n[[jira_transition:Ship It]]");
        handle_reply(&reply, &adapter, &reqwest::Client::new()).await;
    }

    #[tokio::test]
    async fn reply_commands_and_missing_thread_are_ignored() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201))
            .expect(0)
            .mount(&server)
            .await;
        let adapter = JiraAdapter::new(test_config(&server.uri(), None));

        // command replies (reactions/topics) don't map to Jira
        let mut r = jira_reply(Some("PROJ-1"), "👀");
        r.command = Some("add_reaction".into());
        handle_reply(&r, &adapter, &reqwest::Client::new()).await;

        // no thread_id → no issue key → nothing to do
        handle_reply(&jira_reply(None, "text"), &adapter, &reqwest::Client::new()).await;
    }
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test jira::`
Expected: COMPILE ERROR — `handle_reply` not found.

- [ ] **Step 3: Implement handle_reply**

Add above the test module:

```rust
// --- Reply handling ---

pub async fn handle_reply(reply: &GatewayReply, adapter: &JiraAdapter, http: &reqwest::Client) {
    // Reaction/topic commands have no Jira equivalent — ignore, like LINE does.
    if reply.command.is_some() {
        return;
    }
    let Some(issue_key) = reply.channel.thread_id.as_deref() else {
        warn!(channel = %reply.channel.id, "jira reply missing thread_id (issue key), dropping");
        return;
    };
    let (text, transition) = extract_transition(&reply.content.text);
    if text.is_empty() && transition.is_none() {
        return;
    }
    let client = JiraClient::new(
        adapter.config.base_url.clone(),
        adapter.config.email.clone(),
        adapter.config.api_token.clone(),
    );

    if !text.is_empty() {
        let mut result = client.add_comment(http, issue_key, &text).await;
        if let Err(ref e) = result {
            warn!(issue = %issue_key, err = %e, "jira add_comment failed, retrying once");
            result = client.add_comment(http, issue_key, &text).await;
        }
        if let Err(e) = result {
            error!(issue = %issue_key, err = %e, "jira add_comment failed twice, dropping reply");
            return; // don't transition an issue whose reply never landed
        }
        info!(issue = %issue_key, "gateway → jira comment");
    }

    if let Some(name) = transition {
        match client.transition_issue(http, issue_key, &name).await {
            Ok(TransitionOutcome::Applied) => {
                info!(issue = %issue_key, transition = %name, "jira issue transitioned");
            }
            Ok(TransitionOutcome::NotFound(available)) => {
                warn!(issue = %issue_key, transition = %name, "jira transition not found");
                let msg = format!(
                    "OpenAB: transition '{}' not found. Available transitions: {}",
                    name,
                    available.join(", ")
                );
                if let Err(e) = client.add_comment(http, issue_key, &msg).await {
                    error!(issue = %issue_key, err = %e, "jira follow-up comment failed");
                }
            }
            Err(e) => error!(issue = %issue_key, err = %e, "jira transition failed"),
        }
    }
}
```

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test jira::`
Expected: 28 passed.

- [ ] **Step 5: Commit**

```bash
git add gateway/src/adapters/jira.rs
git commit -m "feat(gateway): jira reply handler with agent-controlled transitions"
```

---

### Task 7: Wire into main.rs

**Files:**
- Modify: `gateway/src/main.rs` (AppState ~line 43-75, reply routing ~line 192-199, adapter registration ~line 349-371, AppState init ~line 378-393)

No new unit tests — this task is wiring, verified by compile + full suite + Task 8's E2E. Make these four edits:

- [ ] **Step 1: Add the adapter to AppState**

In `pub struct AppState`, after the `wecom` field:

```rust
    /// Jira adapter (None if Jira disabled)
    pub jira: Option<adapters::jira::JiraAdapter>,
```

- [ ] **Step 2: Add the reply-routing branch**

In `handle_oab_connection`'s `match reply.platform.as_str()`, after the `"wecom"` arm:

```rust
                            "jira" => {
                                if let Some(ref jira) = state_for_recv.jira {
                                    adapters::jira::handle_reply(&reply, jira, &client).await;
                                } else {
                                    warn!("reply for jira but adapter not configured");
                                }
                            }
```

- [ ] **Step 3: Register the adapter in main()**

After the WeCom adapter block (after the `if let Some(ref w) = wecom {...}` route registration) and BEFORE the "no adapters configured" check:

```rust
    // Jira adapter
    let jira = adapters::jira::JiraConfig::from_env().map(adapters::jira::JiraAdapter::new);
    if std::env::var("JIRA_BASE_URL").is_ok() && jira.is_none() {
        anyhow::bail!(
            "JIRA_BASE_URL is set but the jira adapter failed to configure — \
             check JIRA_EMAIL, JIRA_API_TOKEN, JIRA_WEBHOOK_SECRET"
        );
    }
    if let Some(ref j) = jira {
        info!(path = %j.config.webhook_path, "jira adapter enabled");
        app = app.route(&j.config.webhook_path, post(adapters::jira::webhook));
    }
```

Then extend the "no adapters configured" condition with `&& jira.is_none()` and append `, and/or JIRA_BASE_URL + JIRA_EMAIL + JIRA_API_TOKEN + JIRA_WEBHOOK_SECRET` to its message. Finally add `jira,` to the `AppState { ... }` initializer (after `wecom,`).

- [ ] **Step 4: Build and run the full suite**

Run: `cargo build && cargo test`
Expected: builds clean; all tests pass (28 jira + existing suite).

Run: `cargo clippy -- -D warnings 2>&1 | tail -20` — expect no new warnings from jira code (pre-existing warnings elsewhere, if any, are out of scope).

- [ ] **Step 5: Commit**

```bash
git add gateway/src/main.rs
git commit -m "feat(gateway): register jira adapter routes and reply routing"
```

---

### Task 8: Documentation

**Files:**
- Create: `docs/jira.md`
- Modify: `gateway/README.md` (env var table ~line 45-78, endpoints table ~line 79-91, Platform Setup section)

- [ ] **Step 1: Write docs/jira.md**

```markdown
# Jira Cloud — Agent Trigger Guide

Trigger an OpenAB agent from Jira Cloud issue comments and get the result back
as a comment, with optional agent-controlled workflow transitions. Runs through
the standalone [Custom Gateway](../gateway/).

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
```

- [ ] **Step 2: Update gateway/README.md**

- Env var table: append the nine `JIRA_*` rows from the table above.
- Endpoints table: add `| POST /webhook/jira | Jira Cloud webhook receiver |`.
- Platform Setup section: add

```markdown
### Jira Cloud

See [docs/jira.md](../docs/jira.md) for the full setup guide.
```

- Update the ASCII diagram's left column: add `Jira      ──POST──▶` under the existing webhook sources.

- [ ] **Step 3: Commit**

```bash
git add docs/jira.md gateway/README.md
git commit -m "docs: jira adapter setup guide"
```

---

### Task 9: Final verification + manual E2E

- [ ] **Step 1: Full clean check**

Run from `gateway/`:

```bash
cargo fmt --check && cargo clippy -- -D warnings ; cargo test
```

Expected: fmt clean (run `cargo fmt` and re-commit if not), no new clippy warnings in jira code, full suite green. Fix anything found; commit as `fix(gateway): …` or fold into `cargo fmt` commit.

- [ ] **Step 2: Smoke-run the gateway**

```bash
JIRA_BASE_URL=https://example.atlassian.net \
JIRA_EMAIL=x@example.com JIRA_API_TOKEN=t JIRA_WEBHOOK_SECRET=s \
cargo run 2>&1 | head -20
```

Expected log lines: `jira adapter configured`, `jira adapter enabled` with `path=/webhook/jira`, `gateway starting`. Then Ctrl-C.

Also verify fail-fast: `JIRA_BASE_URL=https://example.atlassian.net cargo run` must exit with the "failed to configure" error.

Also verify auth + a fake delivery against the running instance (first command above, in a second terminal):

```bash
curl -s -o /dev/null -w '%{http_code}\n' -X POST 'http://localhost:8080/webhook/jira?token=wrong' -d '{}'   # → 401
curl -s -o /dev/null -w '%{http_code}\n' -X POST 'http://localhost:8080/webhook/jira?token=s' \
  -H 'Content-Type: application/json' \
  -d '{"webhookEvent":"comment_created","issue":{"key":"PROJ-1","fields":{"project":{"key":"PROJ"}}},"comment":{"id":"1","author":{"accountId":"u1","displayName":"H"},"body":"@openab hello","created":"now"}}'
# → 200, and the log shows a get_issue failure (example.atlassian.net rejects) — proving the pipeline fired
```

- [ ] **Step 3: Manual E2E checklist (requires real Jira Cloud + Claude Code)**

Not automatable — record results in the PR/summary:

1. Gateway with real `JIRA_*` env + `cloudflared tunnel --url http://localhost:8080`
2. OAB with `[gateway] url = "ws://localhost:8080/ws"` and `claude-agent-acp` as agent (see `docs/claude-code.md`, `docs/local-dev.md`)
3. Register webhook (comment created, `?token=`) on a test project
4. Comment `@openab summarize this issue` → agent comment appears on the issue
5. Comment `@openab move this to In Progress` → comment + status change
6. Second `@openab` comment on the same issue → reply shows session continuity
7. Confirm the bot's own reply comment does NOT re-trigger (logs show drop)

- [ ] **Step 4: Final commit & wrap-up**

Ensure the working tree is clean (`git status`), all commits on `feature/jira-adapter`. Then use superpowers:finishing-a-development-branch to decide merge/PR.

---

## Self-review notes

- **Spec coverage:** config/env table → Task 1; trigger + mention + strip → Task 2; REST v2 client (get_issue/add_comment/transition with case-insensitive name match + NotFound) → Task 3; stateless full-context prompt incl. reply rules → Task 4; webhook auth (401), malformed→200, event filter, project allowlist, bot-author drop, dedupe, post-ack processing, GatewayEvent mapping (channel=project, thread=issue) → Task 5; reply flow (directive strip anywhere/last-wins, comment retry-once, comment-before-transition ordering, NotFound follow-up, command no-op) → Task 6; main.rs registration + fail-fast → Task 7; docs → Task 8; error-handling table rows are asserted by tests in Tasks 3, 5, 6 and the fail-fast check in Task 9.
- **Out of scope honored:** no attachment downloads, no other webhook events, no k8s changes, no streaming.
- **Type consistency:** `JiraComment`/`JiraUser` defined in Task 3 are used by Task 5's webhook payload and tests; `TriggerInfo`/`compose_prompt` (Task 4) used by Task 5; `TransitionOutcome` (Task 3) used by Task 6; `JiraAdapter { config, dedupe }` (Task 1) used everywhere; `handle_reply(&reply, jira, &client)` signature matches Task 7's call site.
- **Test-count arithmetic** (4, 12, 17, 19, 23, 28) assumes tasks run in order; treat as "all green" if counts drift.
