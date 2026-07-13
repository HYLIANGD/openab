#!/usr/bin/env bash

set -o errexit
set -o nounset
set -o pipefail

show_usage() {
  cat << EOF
Usage: $0 <command> <file_url> <image_repository> <image_tag> [jira-issue] [cluster_scope]

Commands:
 commit     - Commit changes directly to the branch
 pr         - Create a pull request with the changes

Parameters:
 file_url          - GitHub URL of the file to be updated (e.g. github.com/104corp/k8s-aiteam-apps/blob/main/c-agent/overlays/lab/lab.values.yaml)
 image_repository  - The image repository to update (e.g. ghcr.io/104corp/ai-agent-c-agent)
 image_tag         - The new image tag to set (e.g. 1.2.3)
 jira-issue        - (Optional) Jira issue number to include in the update (e.g. PROJ-123)
 cluster_scope     - (Optional) Scope of the change, used in commit message (e.g. "lab", "prod")

Example:
 Commit directly to the branch:
   ./deploy.sh commit \\
     "github.com/104corp/k8s-aiteam-apps/blob/main/c-agent/overlays/lab/lab.values.yaml" \\
     "ghcr.io/104corp/ai-agent-c-agent" \\
     0.2.0-rc.1 \\
     "" \\
     lab
 Create a pull request:
   ./deploy.sh pr \\
     "github.com/104corp/k8s-aiteam-apps/blob/main/c-agent/overlays/lab/lab.values.yaml" \\
     "ghcr.io/104corp/ai-agent-c-agent" \\
     0.2.0 \\
     PROJ-123 \\
     stg
EOF
}

init_env() {
  DRY_RUN="${DRY_RUN:-false}"
  DEBUG="${DEBUG:-false}"
}

check_dependencies() {
  if ! command -v gh &> /dev/null; then
    echo "Error: gh command not found. Please install GitHub CLI." >&2
    return 1
  fi

  : "${GH_TOKEN:?Environment variable GH_TOKEN not found}"
}

debug_log() {
  if [[ "$DEBUG" == "true" ]]; then
    echo "Debug: $*" >&2
  fi
}

parse_file_url() {
  local file_url="$1"
  local component="$2"

  case "$component" in
    "owner")
      echo "$file_url" | sed -n 's|.*github.com/\([^/]*\)/.*|\1|p'
      ;;
    "repo")
      echo "$file_url" | sed -n 's|.*github.com/[^/]*/\([^/]*\)/.*|\1|p'
      ;;
    "branch")
      echo "$file_url" | sed -n 's|.*/blob/\([^/]*\)/.*|\1|p'
      ;;
    "path")
      echo "$file_url" | sed -n 's|.*/blob/[^/]*/\(.*\)|\1|p'
      ;;
  esac
}

download_file_content() {
  local owner="$1"
  local repo="$2"
  local branch="$3"
  local file_path="$4"

  debug_log "Downloading file content from repos/$owner/$repo/contents/$file_path?ref=$branch"
  gh api "repos/$owner/$repo/contents/$file_path?ref=$branch" --jq '.content' | base64 -d
}

get_file_sha() {
  local owner="$1"
  local repo="$2"
  local branch="$3"
  local file_path="$4"

  debug_log "Getting file SHA from repos/$owner/$repo/contents/$file_path?ref=$branch"
  gh api "repos/$owner/$repo/contents/$file_path?ref=$branch" --jq '.sha'
}

update_tag() {
  local current_content="$1"
  local repository="$2"
  local tag="$3"

  debug_log "Updating tag for repository $repository to $tag"
  echo "$current_content" | sed "/repository: ${repository//\//\\/}/{n;s/tag: .*/tag: $tag/;}"
}

update_jira_issue() {
  local current_content="$1"
  local jira_issue="$2"

  if [[ -z "$jira_issue" ]]; then
    echo "$current_content"
    return
  fi

  debug_log "Updating Jira issue to $jira_issue"
  # shellcheck disable=SC2001
  echo "$current_content" | sed "s|corp104\.com/jira-issue: [A-Za-z0-9_-]*|corp104.com/jira-issue: $jira_issue|g"
}

upload_file_content() {
  local owner="$1"
  local repo="$2"
  local branch="$3"
  local file_path="$4"
  local content="$5"
  local sha="$6"
  local repository="$7"
  local tag="$8"
  local scope="${9:+(${9})}"

  local content_with_newline="$content"
  # Always ensure content ends with a newline
  [[ "${content: -1}" != $'\n' ]] && content_with_newline+=$'\n'
  local content_base64
  content_base64=$(printf '%s' "$content_with_newline" | base64 | tr -d '\n')

  debug_log "Uploading content to repos/$owner/$repo/contents/$file_path on branch $branch"
  if [[ "$DRY_RUN" == "true" ]]; then
    debug_log "dry run enabled, skipping upload"
  else
    result="$(gh api -X PUT "repos/$owner/$repo/contents/$file_path" \
      -f message="chore${scope}: update image ${repository} to ${tag}" \
      -f content="$content_base64" \
      -f sha="$sha" \
      -f branch="$branch")"
    debug_log "$result"
  fi
  debug_log "Content updated successfully"
}

get_branch_sha() {
  local owner="$1"
  local repo="$2"
  local branch="$3"

  debug_log "Getting branch SHA for $branch in $owner/$repo"
  gh api "repos/$owner/$repo/git/refs/heads/$branch" --jq '.object.sha'
}

create_new_branch() {
  local owner="$1"
  local repo="$2"
  local pr_branch="$3"
  local sha="$4"

  debug_log "Creating new branch $pr_branch from SHA $sha in $owner/$repo"
  if [[ "$DRY_RUN" == "true" ]]; then
    debug_log "dry run enabled, skipping branch creation"
  else
    result="$(gh api -X POST "repos/$owner/$repo/git/refs" \
    -f ref="refs/heads/$pr_branch" \
    -f sha="$sha")"
    debug_log "$result"
  fi
}

create_pull_request() {
  local owner="$1"
  local repo="$2"
  local base_branch="$3"
  local head_branch="$4"
  local scope="${5:+($5)}"

  debug_log "Creating pull request from $head_branch to $base_branch in $owner/$repo"
  if [[ "$DRY_RUN" == "true" ]]; then
    debug_log "Dry run enabled, skipping PR creation"
  else
    gh pr create \
      --repo "$owner/$repo" \
      --base "$base_branch" \
      --head "$head_branch" \
      --title "chore${scope}: update image ${repository} to ${tag}" \
      --body "Update image ${repository} to ${tag}"
  fi
  debug_log "Pull request created successfully"
}

update_file() {
  local owner="$1"
  local repo="$2"
  local base_branch="$3"
  local head_branch="$4"
  local file_path="$5"
  local repository="$6"
  local tag="$7"
  local jira_issue="${8:-}"
  local scope="${9:-}"

  local current_content
  current_content=$(download_file_content "$owner" "$repo" "$base_branch" "$file_path")
  debug_log "current_content=$current_content"

  local new_content
  new_content=$(update_tag "$current_content" "$repository" "$tag")
  new_content=$(update_jira_issue "$new_content" "$jira_issue")
  debug_log "new_content=$new_content"

  if [[ "$current_content" == "$new_content" ]]; then
    echo "No changes detected, skipping update" >&2
    exit 0
  fi

  local sha
  sha=$(get_file_sha "$owner" "$repo" "$head_branch" "$file_path")
  debug_log "sha=$sha"

  upload_file_content "$owner" "$repo" "$head_branch" "$file_path" "$new_content" "$sha" "$repository" "$tag" "$scope"
}

handle_commit_command() {
  local file_url="${1:?File URL required}"
  local repository="${2:?Repository required}"
  local tag="${3##*/}"
  local jira_issue="${4:-}"
  local scope="${5:-}"
  : "${tag:?Tag required}"

  local file_path
  local owner
  local repo
  local branch
  file_path=$(parse_file_url "$file_url" "path")
  owner=$(parse_file_url "$file_url" "owner")
  repo=$(parse_file_url "$file_url" "repo")
  branch=$(parse_file_url "$file_url" "branch")
  debug_log "Parsed URL: file_path=$file_path, owner=$owner, repo=$repo, branch=$branch, scope=$scope"

  update_file "$owner" "$repo" "$branch" "$branch" "$file_path" "$repository" "$tag" "$jira_issue" "$scope"
}

handle_pr_command() {
  local file_url="${1:?File URL required}"
  local repository="${2:?Repository required}"
  local tag="${3##*/}"
  local jira_issue="${4:-}"
  local scope="${5:-}"
  : "${tag:?Tag required}"

  local file_path owner repo branch
  file_path=$(parse_file_url "$file_url" "path")
  owner=$(parse_file_url "$file_url" "owner")
  repo=$(parse_file_url "$file_url" "repo")
  branch=$(parse_file_url "$file_url" "branch")

  local repository_basename="${repository##*/}"
  local timestamp
  timestamp=$(date +%Y%m%d%H%M%S)
  local pr_branch="update-image-${repository_basename}-${tag}-${timestamp}"

  local branch_sha
  branch_sha=$(get_branch_sha "$owner" "$repo" "$branch")
  debug_log "branch_sha=$branch_sha"

  create_new_branch "$owner" "$repo" "$pr_branch" "$branch_sha"

  update_file "$owner" "$repo" "$branch" "$pr_branch" "$file_path" "$repository" "$tag" "$jira_issue" "$scope"

  create_pull_request "$owner" "$repo" "$branch" "$pr_branch" "$scope"
}

main() {
  init_env

  case "${1:-}" in
    "commit")
      check_dependencies || exit 1
      handle_commit_command "${2:-}" "${3:-}" "${4:-}" "${5:-}" "${6:-}"
      ;;
    "pr")
      check_dependencies || exit 1
      handle_pr_command "${2:-}" "${3:-}" "${4:-}" "${5:-}" "${6:-}"
      ;;
    "usage"|"help"|--help|-h|"")
      show_usage
      ;;
    *)
      echo "Error: Unknown command" >&2
      exit 1
  esac
}

if [[ "${BASH_SOURCE[0]}" == "${0}" ]]; then
  main "$@"
fi
