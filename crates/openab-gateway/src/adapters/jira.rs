use axum::extract::{Query, State};
use serde::Deserialize;
use std::sync::Arc;
use tracing::{error, info, warn};

use super::feishu::DedupeCache;
use crate::schema::{ChannelInfo, GatewayEvent, GatewayReply, SenderInfo};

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

/// Live "status comment" mirroring the agent's reaction set for one turn.
/// Jira has no message reactions, so 👀/⚡ land in a dedicated comment that is
/// edited in place; the final text reply then REPLACES that comment's body
/// (one comment per turn, Discord edit-streaming feel).
struct ReactionState {
    comment_id: String,
    emojis: Vec<String>,
    created: std::time::Instant,
}

/// Post-reply grace window during which reaction commands are swallowed —
/// core sends its "done" choreography (👍 + mood) AFTER the reply, which
/// would otherwise spawn a fresh status comment.
const REACTION_SWALLOW_SECS: u64 = 30;

enum ReactionSlot {
    Active(ReactionState),
    /// A reply just consumed the status comment at this instant.
    Consumed(std::time::Instant),
}

pub struct JiraAdapter {
    pub config: JiraConfig,
    pub dedupe: DedupeCache,
    /// key: issue key (turns are serialized per issue by core's dispatcher)
    reactions: std::sync::Mutex<std::collections::HashMap<String, ReactionSlot>>,
}

impl JiraAdapter {
    pub fn new(config: JiraConfig) -> Self {
        let dedupe = DedupeCache::new(config.dedupe_ttl_secs);
        Self {
            config,
            dedupe,
            reactions: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }
}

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
pub fn strip_triggers(
    body: &str,
    trigger_words: &[String],
    bot_account_id: Option<&str>,
) -> String {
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
        let raw = &out[after..after + rel_end];
        if raw.contains('\n') || raw.contains("[[") {
            break; // ]] belongs to something else — treat as unclosed, preserve
        }
        let value = raw.trim().to_string();
        if !value.is_empty() {
            name = Some(value);
        }
        out.replace_range(start..after + rel_end + 2, "");
    }
    (out.trim().to_string(), name)
}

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

#[derive(Debug)]
pub enum TransitionOutcome {
    Applied,
    /// Requested name matched nothing; carries the available transition names.
    NotFound(Vec<String>),
}

/// Read the response body (truncated) into an error for ops-debuggable failures.
async fn http_error(context: &str, resp: reqwest::Response) -> anyhow::Error {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let snippet: String = body.chars().take(300).collect();
    anyhow::anyhow!("{context}: HTTP {status} {snippet}")
}

/// Issue keys are interpolated into URL paths; reject anything that could
/// rewrite the path or query ("PROJ-123" shape only).
fn validate_issue_key(key: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !key.is_empty()
            && key.len() <= 64
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "invalid issue key: {key:?}"
    );
    Ok(())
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
        client
            .get(url)
            .basic_auth(&self.email, Some(&self.api_token))
    }

    fn post(&self, client: &reqwest::Client, url: &str) -> reqwest::RequestBuilder {
        client
            .post(url)
            .basic_auth(&self.email, Some(&self.api_token))
    }

    pub async fn get_issue(
        &self,
        client: &reqwest::Client,
        key: &str,
    ) -> anyhow::Result<JiraIssue> {
        validate_issue_key(key)?;
        let url = format!(
            "{}/rest/api/2/issue/{key}?fields=summary,description,status,comment,attachment",
            self.base_url
        );
        let resp = self.get(client, &url).send().await?;
        if !resp.status().is_success() {
            return Err(http_error(&format!("get_issue {key}"), resp).await);
        }
        Ok(resp.json().await?)
    }

    /// Returns the created comment id (empty string if Jira's response omits it).
    pub async fn add_comment(
        &self,
        client: &reqwest::Client,
        key: &str,
        body: &str,
    ) -> anyhow::Result<String> {
        validate_issue_key(key)?;
        let url = format!("{}/rest/api/2/issue/{key}/comment", self.base_url);
        let resp = self
            .post(client, &url)
            .json(&serde_json::json!({ "body": body }))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(http_error(&format!("add_comment {key}"), resp).await);
        }
        let json: serde_json::Value = resp.json().await.unwrap_or_default();
        Ok(json["id"].as_str().unwrap_or_default().to_string())
    }

    pub async fn update_comment(
        &self,
        client: &reqwest::Client,
        key: &str,
        comment_id: &str,
        body: &str,
    ) -> anyhow::Result<()> {
        validate_issue_key(key)?;
        validate_issue_key(comment_id)?; // same charset rule guards the URL path
        let url = format!("{}/rest/api/2/issue/{key}/comment/{comment_id}", self.base_url);
        let resp = client
            .put(&url)
            .basic_auth(&self.email, Some(&self.api_token))
            .json(&serde_json::json!({ "body": body }))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(http_error(&format!("update_comment {key}/{comment_id}"), resp).await);
        }
        Ok(())
    }

    pub async fn delete_comment(
        &self,
        client: &reqwest::Client,
        key: &str,
        comment_id: &str,
    ) -> anyhow::Result<()> {
        validate_issue_key(key)?;
        validate_issue_key(comment_id)?;
        let url = format!("{}/rest/api/2/issue/{key}/comment/{comment_id}", self.base_url);
        let resp = client
            .delete(&url)
            .basic_auth(&self.email, Some(&self.api_token))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(http_error(&format!("delete_comment {key}/{comment_id}"), resp).await);
        }
        Ok(())
    }

    pub async fn transition_issue(
        &self,
        client: &reqwest::Client,
        key: &str,
        name: &str,
    ) -> anyhow::Result<TransitionOutcome> {
        validate_issue_key(key)?;
        let url = format!("{}/rest/api/2/issue/{key}/transitions", self.base_url);
        let resp = self.get(client, &url).send().await?;
        if !resp.status().is_success() {
            return Err(http_error(&format!("get transitions {key}"), resp).await);
        }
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
        if !resp.status().is_success() {
            return Err(http_error(&format!("transition {key}"), resp).await);
        }
        Ok(TransitionOutcome::Applied)
    }
}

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
    let _ = writeln!(
        p,
        "You are handling Jira issue {} in project {}.\n",
        issue.key, project_key
    );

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
        .map(|c| {
            c.comments
                .iter()
                .filter(|c| c.id != trigger.comment_id)
                .collect()
        })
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
    let _ = writeln!(
        p,
        "- Write your reply in Jira wiki markup (it will be posted as an issue comment)."
    );
    let _ = writeln!(p, "- To transition the issue, put [[jira_transition:<transition name>]] alone on the final line of your reply. Omit it to leave the status unchanged.");
    p
}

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
    let author_id = comment
        .author
        .as_ref()
        .and_then(|a| a.account_id.as_deref());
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
        let Some(ref adapter) = state2.jira else {
            return;
        };
        process_trigger(
            adapter,
            &state2.client,
            &state2.event_tx,
            &issue_key,
            &project_key,
            &comment,
        )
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
            id: author
                .and_then(|a| a.account_id.clone())
                .unwrap_or_default(),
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

// --- Reply handling ---

pub async fn handle_reply(reply: &GatewayReply, adapter: &JiraAdapter, http: &reqwest::Client) {
    match reply.command.as_deref() {
        // Discord-style status reactions → mirrored as an edited-in-place comment.
        Some("add_reaction") | Some("remove_reaction") => {
            handle_reaction(reply, adapter, http).await;
            return;
        }
        // Other commands (create_topic, …) have no Jira equivalent — ignore, like LINE does.
        Some(_) => return,
        None => {}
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
        // Consume the live status comment: the reply replaces its body so one
        // turn produces exactly one comment (👀 → … → final answer). The
        // Consumed marker swallows core's post-reply 👍/mood choreography.
        let status_comment = {
            let mut map = adapter.reactions.lock().unwrap_or_else(|e| e.into_inner());
            match map.insert(
                issue_key.to_string(),
                ReactionSlot::Consumed(std::time::Instant::now()),
            ) {
                Some(ReactionSlot::Active(st)) => Some(st.comment_id),
                _ => None,
            }
        };

        let mut result = match &status_comment {
            Some(id) => client.update_comment(http, issue_key, id, &text).await,
            None => client.add_comment(http, issue_key, &text).await.map(|_| ()),
        };
        if let Err(ref e) = result {
            warn!(issue = %issue_key, err = %e, "jira reply delivery failed, retrying as new comment");
            result = client.add_comment(http, issue_key, &text).await.map(|_| ());
        }
        if let Err(e) = result {
            error!(issue = %issue_key, err = %e, "jira reply failed twice, dropping");
            return; // don't transition an issue whose reply never landed
        }
        info!(issue = %issue_key, edited_status = status_comment.is_some(), "gateway → jira comment");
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

/// What the reaction state machine decided to do, resolved while holding the
/// lock; the HTTP call happens after release.
enum ReactionAction {
    Create,
    Update(String, String),
    Delete(String),
    Nothing,
}

async fn handle_reaction(reply: &GatewayReply, adapter: &JiraAdapter, http: &reqwest::Client) {
    let Some(issue_key) = reply.channel.thread_id.as_deref() else {
        return;
    };
    let emoji = reply.content.text.trim().to_string();
    if emoji.is_empty() {
        return;
    }
    let is_add = reply.command.as_deref() == Some("add_reaction");
    let key = issue_key.to_string();

    let action = {
        let mut map = adapter.reactions.lock().unwrap_or_else(|e| e.into_inner());
        // Bounded memory: sweep abandoned entries (e.g. a flow that died mid-turn).
        if map.len() > 500 {
            map.retain(|_, s| match s {
                ReactionSlot::Active(st) => st.created.elapsed().as_secs() < 3600,
                ReactionSlot::Consumed(t) => t.elapsed().as_secs() < REACTION_SWALLOW_SECS,
            });
        }
        match map.get_mut(&key) {
            // Post-reply choreography (👍/mood) inside the grace window → swallow.
            Some(ReactionSlot::Consumed(t)) if t.elapsed().as_secs() < REACTION_SWALLOW_SECS => {
                return;
            }
            Some(ReactionSlot::Consumed(_)) | None => {
                if is_add {
                    ReactionAction::Create
                } else {
                    ReactionAction::Nothing
                }
            }
            Some(ReactionSlot::Active(st)) => {
                if is_add {
                    if st.emojis.contains(&emoji) {
                        return; // duplicate add — comment already shows it
                    }
                    st.emojis.push(emoji.clone());
                } else {
                    let before = st.emojis.len();
                    st.emojis.retain(|e| e != &emoji);
                    if st.emojis.len() == before {
                        return; // removing something we never showed
                    }
                }
                if st.emojis.is_empty() {
                    let id = st.comment_id.clone();
                    map.remove(&key);
                    ReactionAction::Delete(id)
                } else {
                    ReactionAction::Update(st.comment_id.clone(), st.emojis.join(" "))
                }
            }
        }
    };

    let client = JiraClient::new(
        adapter.config.base_url.clone(),
        adapter.config.email.clone(),
        adapter.config.api_token.clone(),
    );
    match action {
        ReactionAction::Create => match client.add_comment(http, issue_key, &emoji).await {
            Ok(id) if !id.is_empty() => {
                let mut map = adapter.reactions.lock().unwrap_or_else(|e| e.into_inner());
                map.insert(
                    key,
                    ReactionSlot::Active(ReactionState {
                        comment_id: id,
                        emojis: vec![emoji],
                        created: std::time::Instant::now(),
                    }),
                );
            }
            Ok(_) => warn!(issue = %issue_key, "jira status comment created but no id returned"),
            Err(e) => warn!(issue = %issue_key, err = %e, "jira status comment create failed"),
        },
        ReactionAction::Update(id, body) => {
            if let Err(e) = client.update_comment(http, issue_key, &id, &body).await {
                warn!(issue = %issue_key, err = %e, "jira status comment update failed");
            }
        }
        ReactionAction::Delete(id) => {
            if let Err(e) = client.delete_comment(http, issue_key, &id).await {
                warn!(issue = %issue_key, err = %e, "jira status comment delete failed");
            }
        }
        ReactionAction::Nothing => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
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

    #[test]
    fn config_empty_trigger_words_disables_adapter() {
        let m = env(&[
            ("JIRA_BASE_URL", "https://acme.atlassian.net"),
            ("JIRA_EMAIL", "bot@acme.com"),
            ("JIRA_API_TOKEN", "tok"),
            ("JIRA_WEBHOOK_SECRET", "s3cret"),
            ("JIRA_TRIGGER_WORDS", ", ,"),
        ]);
        assert!(JiraConfig::from_reader(read_from(&m)).is_none());
    }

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
        assert_eq!(
            strip_triggers("請 @openab 修正", &w, None),
            "請  修正".trim()
        );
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

    #[test]
    fn extract_transition_value_never_spans_newline() {
        let input = "see [[jira_transition:Done\nmore text ]] tail";
        let (text, t) = extract_transition(input);
        assert_eq!(text, input);
        assert_eq!(t, None);
    }

    #[test]
    fn extract_transition_value_never_spans_nested_open() {
        let input = "a [[jira_transition:[[jira_transition:Done]] b";
        let (text, t) = extract_transition(input);
        // inner well-formed directive handling is not required; the only
        // guarantee is: no panic, no text loss beyond directives, no garbage name
        assert!(t.is_none() || t.as_deref() == Some("Done"));
        assert!(text.contains('a') && text.contains('b'));
    }

    #[test]
    fn trigger_substring_matching_is_pinned() {
        // Literal-substring design tradeoff, pinned deliberately:
        // "@openab" inside a longer token still triggers.
        let w = words(&["@openab"]);
        assert!(is_triggered("user@openab.example.com says hi", &w, None));
    }

    use wiremock::matchers::{body_json, header, header_exists, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn jira_client(server: &MockServer) -> JiraClient {
        JiraClient::new(server.uri(), "bot@acme.com".into(), "tok".into())
    }

    #[tokio::test]
    async fn get_issue_fetches_and_parses() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1"))
            .and(query_param(
                "fields",
                "summary,description,status,comment,attachment",
            ))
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
            .and(body_json(
                serde_json::json!({"body": "h1. Done\nFixed it."}),
            ))
            .and(header("authorization", "Basic Ym90QGFjbWUuY29tOnRvaw=="))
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
    async fn http_errors_include_response_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_string(r#"{"errorMessages":["field 'x' is required"]}"#),
            )
            .mount(&server)
            .await;
        let err = jira_client(&server)
            .add_comment(&reqwest::Client::new(), "PROJ-1", "hi")
            .await
            .unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("HTTP 400"));
        assert!(msg.contains("field 'x' is required"));
    }

    #[tokio::test]
    async fn issue_key_with_path_characters_is_rejected() {
        let server = MockServer::start().await;
        let err = jira_client(&server)
            .get_issue(&reqwest::Client::new(), "PROJ-1/../evil?x=1")
            .await
            .unwrap_err();
        assert!(format!("{err}").contains("invalid issue key"));
    }

    #[tokio::test]
    async fn transition_post_failure_is_err() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "transitions": [{"id": "21", "name": "In Progress"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/transitions"))
            .respond_with(ResponseTemplate::new(400).set_body_string("validator failed"))
            .mount(&server)
            .await;
        let err = jira_client(&server)
            .transition_issue(&reqwest::Client::new(), "PROJ-1", "In Progress")
            .await
            .unwrap_err();
        assert!(format!("{err}").contains("validator failed"));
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
        let reply = jira_reply(
            Some("PROJ-1"),
            "Fixed. See PR #12.\n\n[[jira_transition:In Review]]",
        );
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
        handle_reply(
            &jira_reply(Some("PROJ-1"), "Analysis attached."),
            &adapter,
            &reqwest::Client::new(),
        )
        .await;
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

        // non-reaction commands (topics) don't map to Jira
        let mut r = jira_reply(Some("PROJ-1"), "topic name");
        r.command = Some("create_topic".into());
        handle_reply(&r, &adapter, &reqwest::Client::new()).await;

        // no thread_id → no issue key → nothing to do (text and reaction alike)
        handle_reply(&jira_reply(None, "text"), &adapter, &reqwest::Client::new()).await;
        let mut r = jira_reply(None, "👀");
        r.command = Some("add_reaction".into());
        handle_reply(&r, &adapter, &reqwest::Client::new()).await;

        // remove_reaction with no prior status comment → nothing to do
        let mut r = jira_reply(Some("PROJ-1"), "👀");
        r.command = Some("remove_reaction".into());
        handle_reply(&r, &adapter, &reqwest::Client::new()).await;
    }

    fn reaction_reply(cmd: &str, emoji: &str) -> GatewayReply {
        let mut r = jira_reply(Some("PROJ-1"), emoji);
        r.command = Some(cmd.into());
        r.reply_to = "trig-1".into();
        r
    }

    #[tokio::test]
    async fn reactions_lifecycle_status_comment() {
        let server = MockServer::start().await;
        // 1st add_reaction → create status comment, remember its id
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .and(body_json(serde_json::json!({"body": "👀"})))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "900"})))
            .expect(1)
            .mount(&server)
            .await;
        // 2nd add_reaction → edit the same comment in place
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1/comment/900"))
            .and(body_json(serde_json::json!({"body": "👀 ⚡"})))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        // remove 👀 → edit again
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1/comment/900"))
            .and(body_json(serde_json::json!({"body": "⚡"})))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        // remove ⚡ (last) → delete the status comment
        Mock::given(method("DELETE"))
            .and(path("/rest/api/2/issue/PROJ-1/comment/900"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let adapter = JiraAdapter::new(test_config(&server.uri(), None));
        let client = reqwest::Client::new();
        handle_reply(&reaction_reply("add_reaction", "👀"), &adapter, &client).await;
        handle_reply(&reaction_reply("add_reaction", "⚡"), &adapter, &client).await;
        handle_reply(&reaction_reply("remove_reaction", "👀"), &adapter, &client).await;
        handle_reply(&reaction_reply("remove_reaction", "⚡"), &adapter, &client).await;

        // after full removal the state is gone: another remove is a no-op
        handle_reply(&reaction_reply("remove_reaction", "⚡"), &adapter, &client).await;
    }

    #[tokio::test]
    async fn reaction_duplicate_add_is_idempotent() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "901"})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0) // same emoji again → no edit
            .mount(&server)
            .await;

        let adapter = JiraAdapter::new(test_config(&server.uri(), None));
        let client = reqwest::Client::new();
        handle_reply(&reaction_reply("add_reaction", "👀"), &adapter, &client).await;
        handle_reply(&reaction_reply("add_reaction", "👀"), &adapter, &client).await;
    }

    #[tokio::test]
    async fn reply_consumes_status_comment_and_swallows_post_reply_reactions() {
        let server = MockServer::start().await;
        // status comment created by first reaction
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .and(body_json(serde_json::json!({"body": "👀"})))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "950"})))
            .expect(1)
            .mount(&server)
            .await;
        // the text reply EDITS the status comment in place instead of posting a new one
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1/comment/950"))
            .and(body_json(serde_json::json!({"body": "分析完成,結論如下。"})))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;
        // catch-all: no OTHER comment may be created and nothing deleted
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;

        let adapter = JiraAdapter::new(test_config(&server.uri(), None));
        let client = reqwest::Client::new();
        handle_reply(&reaction_reply("add_reaction", "👀"), &adapter, &client).await;
        handle_reply(&jira_reply(Some("PROJ-1"), "分析完成,結論如下。"), &adapter, &client).await;
        // core's post-reply choreography (👍 + mood) arrives late → swallowed, no new comment
        handle_reply(&reaction_reply("add_reaction", "👍"), &adapter, &client).await;
        handle_reply(&reaction_reply("remove_reaction", "👀"), &adapter, &client).await;
        handle_reply(&reaction_reply("add_reaction", "😊"), &adapter, &client).await;
    }

    #[tokio::test]
    async fn reply_update_failure_falls_back_to_new_comment() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .and(body_json(serde_json::json!({"body": "👀"})))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "960"})))
            .expect(1)
            .mount(&server)
            .await;
        // status comment was deleted by a human mid-turn → edit 404s
        Mock::given(method("PUT"))
            .and(path("/rest/api/2/issue/PROJ-1/comment/960"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        // fallback: reply lands as a fresh comment
        Mock::given(method("POST"))
            .and(path("/rest/api/2/issue/PROJ-1/comment"))
            .and(body_json(serde_json::json!({"body": "回覆內容"})))
            .respond_with(ResponseTemplate::new(201).set_body_string("{}"))
            .expect(1)
            .mount(&server)
            .await;

        let adapter = JiraAdapter::new(test_config(&server.uri(), None));
        let client = reqwest::Client::new();
        handle_reply(&reaction_reply("add_reaction", "👀"), &adapter, &client).await;
        handle_reply(&jira_reply(Some("PROJ-1"), "回覆內容"), &adapter, &client).await;
    }
}
