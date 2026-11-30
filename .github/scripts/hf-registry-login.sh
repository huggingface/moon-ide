#!/usr/bin/env bash
# Log docker in to cr.hf.co for one container repo, with no secret: the
# job's GitHub OIDC token is exchanged for a short-lived Hub token bound
# to that repo (the repo's trusted publisher allows `huggingface/moon-ide`
# on `main`). The job needs `permissions: id-token: write`.
#
# Usage: hf-registry-login.sh huggingface/moon-base
#
# A token is bound to one repo, and docker keeps one login per registry
# host: log in again before pushing to another repo.
set -euo pipefail

repo="$1"
oidc=$(curl -fsS -H "Authorization: Bearer ${ACTIONS_ID_TOKEN_REQUEST_TOKEN}" \
	"${ACTIONS_ID_TOKEN_REQUEST_URL}&audience=https://huggingface.co" | jq -r .value)
token=$(jq -n --arg t "$oidc" --arg r "containers/${repo}" '{
	grant_type: "urn:ietf:params:oauth:grant-type:token-exchange",
	subject_token: $t,
	subject_token_type: "urn:ietf:params:oauth:token-type:id_token",
	resource: $r
}' | curl -fsS -X POST -H "Content-Type: application/json" --data @- https://huggingface.co/oauth/token | jq -r .access_token)
echo "::add-mask::${token}"
echo "$token" | docker login cr.hf.co --username oauth2 --password-stdin
