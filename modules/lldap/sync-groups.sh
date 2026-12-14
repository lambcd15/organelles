# Creates the groups in DECLARED_GROUPS (a JSON array) that LLDAP lacks and, when
# PRUNE_GROUPS is true, deletes those it holds beyond them, but never its own lldap_* groups.
token=$(jq -n --arg username "$ADMIN_USER" --rawfile password "$CREDENTIALS_DIRECTORY/admin-password" \
    '{ $username, password: $password | rtrimstr("\n") }' |
  curl -sSf -H 'Content-Type: application/json' -d @- "$LLDAP_URL/auth/simple/login" | jq -er .token) || {
  echo "Signing in to LLDAP at $LLDAP_URL as $ADMIN_USER failed; check the admin-password secret matches LLDAP's" >&2
  exit 1
}
graphql() {
  local response
  response=$(jq -n --arg query "$1" --argjson variables "$2" '{ $query, $variables }' |
    curl -sSf -H "Authorization: Bearer $token" -H 'Content-Type: application/json' -d @- "$LLDAP_URL/api/graphql")
  if jq -e .errors <<<"$response" >/dev/null; then
    echo "LLDAP rejected the query $1 with $2: $(jq -c .errors <<<"$response")" >&2
    return 1
  fi
  jq -c .data <<<"$response"
}
existing=$(graphql '{ groups { id displayName } }' '{}')
jq -r --argjson declared "$DECLARED_GROUPS" '$declared - [.groups[].displayName] | .[]' <<<"$existing" |
  while read -r name; do
    graphql 'mutation ($name: String!) { createGroup(name: $name) { id } }' "$(jq -n --arg name "$name" '{ $name }')" >/dev/null
    echo "Created group $name"
  done
if [[ $PRUNE_GROUPS == true ]]; then
  jq -c --argjson declared "$DECLARED_GROUPS" '.groups[]
      | select(.displayName as $name | $declared | index($name) | not)
      | select(.displayName | startswith("lldap_") | not)' <<<"$existing" |
    while read -r group; do
      graphql 'mutation ($id: Int!) { deleteGroup(groupId: $id) { ok } }' "$(jq '{ id }' <<<"$group")" >/dev/null
      echo "Deleted group $(jq -r .displayName <<<"$group"), which the site does not name"
    done
fi
