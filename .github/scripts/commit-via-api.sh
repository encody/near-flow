#!/usr/bin/env bash
# commit-via-api.sh <branch> <message>: commits the changed files under
# starter/ to <branch>, made from HEAD (or reset to it), through GitHub's API.
# GitHub signs a commit made this way, and the repository's rules want the
# commits of a bot's PR signed. Needs GH_TOKEN and GITHUB_REPOSITORY.
set -euo pipefail
branch=$1 message=$2 head=$(git rev-parse HEAD) work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
gh api "repos/$GITHUB_REPOSITORY/git/refs" -f ref="refs/heads/$branch" -f sha="$head" >/dev/null 2>&1 ||
  gh api -X PATCH "repos/$GITHUB_REPOSITORY/git/refs/heads/$branch" -f sha="$head" -F force=true >/dev/null
git diff --name-only -- starter | while read -r path; do
  base64 -w0 "$path" >"$work/contents"
  jq -n --arg path "$path" --rawfile contents "$work/contents" '{$path, $contents}'
done | jq -s . >"$work/additions.json"
jq -n --arg repo "$GITHUB_REPOSITORY" --arg branch "$branch" --arg head "$head" --arg message "$message" \
  --slurpfile additions "$work/additions.json" '{
    query: "mutation($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid } } }",
    variables: {input: {
      branch: {repositoryNameWithOwner: $repo, branchName: $branch},
      expectedHeadOid: $head,
      message: {headline: $message},
      fileChanges: {additions: $additions[0]}
    }}
  }' >"$work/request.json"
gh api graphql --input "$work/request.json" -q .data.createCommitOnBranch.commit.oid
