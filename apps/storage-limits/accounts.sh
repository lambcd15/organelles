# Writes LLDAP's people, with their groups, to ACCOUNTS_FILE
set -euo pipefail
token=$(jq -n --arg username "$ADMIN_USER" --rawfile password "$CREDENTIALS_DIRECTORY/admin-password" \
    '{ $username, password: $password | rtrimstr("\n") }' |
  curl -sSf -H 'Content-Type: application/json' -d @- "$LLDAP_URL/auth/simple/login" | jq -er .token)
# The token goes in by a file, as arguments are for anyone to read
curl -sSf -H @<(printf 'Authorization: Bearer %s' "$token") -H 'Content-Type: application/json' \
    -d '{ "query": "{ users { id email displayName groups { displayName } } }" }' "$LLDAP_URL/api/graphql" |
  jq -e '.data.users // error("LLDAP listed nobody")' > "$ACCOUNTS_FILE.new"
mv "$ACCOUNTS_FILE.new" "$ACCOUNTS_FILE"
