#!/usr/bin/env bash
# Exercise the same replay contract on local Redis with and without TLS.
set -euo pipefail
dir=$(mktemp -d)
pids=()
cleanup() {
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
  wait
  rm -rf -- "$dir"
}
trap cleanup EXIT

openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=RedisTestCA \
  -addext basicConstraints=critical,CA:TRUE -keyout "$dir/ca.secret" -out "$dir/ca.crt" 2>"$dir/openssl.log"
openssl req -newkey rsa:2048 -nodes -subj /CN=localhost \
  -keyout "$dir/server.secret" -out "$dir/request" 2>>"$dir/openssl.log"
printf 'subjectAltName=IP:127.0.0.1,DNS:localhost\nbasicConstraints=CA:FALSE\n' > "$dir/extensions"
openssl x509 -req -in "$dir/request" -CA "$dir/ca.crt" -CAkey "$dir/ca.secret" \
  -CAcreateserial -days 1 -extfile "$dir/extensions" -out "$dir/server.crt"

start() {
  local port=$1
  shift
  mkdir "$dir/$port"
  redis-server --bind 127.0.0.1 --dir "$dir/$port" --save '' --appendonly no \
    --tls-cert-file "$dir/server.crt" --tls-key-file "$dir/server.secret" \
    --tls-ca-cert-file "$dir/ca.crt" --tls-auth-clients no "$@" >"$dir/$port/log" 2>&1 &
  pids+=("$!")
  for _ in {1..100}; do
    if ! kill -0 "$!" 2>/dev/null; then break; fi
    if grep -qi 'ready to accept connections' "$dir/$port/log"; then return; fi
    sleep .1
  done
  cat "$dir/$port/log"
  exit 1
}

check() {
  echo "Checking $1"
  TEST_REDIS_URL="$1" SSL_CERT_FILE="$dir/ca.crt" \
    cargo test --offline --locked --workspace --all-features --test redis_storage -- --ignored
}

start 16379 --port 16379 --tls-port 16380
check redis://127.0.0.1:16379/0
check rediss://127.0.0.1:16380/0
for scheme in redis rediss; do
  cli=(redis-cli)
  base=17000
  if [[ $scheme == rediss ]]; then
    base=18000
    cli+=(--tls --cacert "$dir/ca.crt")
  fi
  nodes=()
  for i in 1 2 3; do
    port=$((base+i))
    nodes+=("127.0.0.1:$port")
    ports=(--port "$port")
    if [[ $scheme == rediss ]]; then
      ports=(--port 0 --tls-port "$port" --tls-cluster yes --tls-replication yes)
    fi
    start "$port" "${ports[@]}" --cluster-enabled yes --cluster-node-timeout 3000
  done
  "${cli[@]}" --cluster create "${nodes[@]}" --cluster-yes --cluster-replicas 0
  for i in 1 2 3; do
    for _ in {1..100}; do
      if "${cli[@]}" -p "$((base+i))" cluster info | grep cluster_state:ok >/dev/null; then break; fi
      sleep .1
    done
    "${cli[@]}" -p "$((base+i))" cluster info | grep cluster_state:ok >/dev/null
  done
  check "$scheme-cluster://${nodes[0]}?node=${nodes[1]}&node=${nodes[2]}"
done
