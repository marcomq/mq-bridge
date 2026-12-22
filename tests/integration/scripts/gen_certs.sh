#!/usr/bin/env bash
set -euo pipefail

CMD=${1:-}
OUT_ROOT="$(cd "$(dirname "$0")/.." && pwd)/docker-compose"

usage() {
  cat <<EOF
Usage: $0 <service>
Services:
  ibm-mq    - generate CA and key repository for IBM MQ (output: $OUT_ROOT/ibm-mq-certs)
  http      - generate CA and cert/key for HTTP TLS tests (output: $OUT_ROOT/http-certs)
  grpc      - generate CA and cert/key for gRPC TLS tests (output: $OUT_ROOT/grpc-certs)
EOF
  exit 1
}

if [[ -z "$CMD" ]]; then
  usage
fi

BASE_CERT_DIR="$OUT_ROOT/certs"

set_tree_permissions() {
  local dir="$1"
  find "$dir" -type d -exec chmod 755 {} + 2>/dev/null || true
  find "$dir" -type f -exec chmod 644 {} + 2>/dev/null || true
}

ensure_base_certs() {
  mkdir -p "$BASE_CERT_DIR"
  # If server.pem already exists assume base certs present
  if [[ -f "$BASE_CERT_DIR/server.pem" && -f "$BASE_CERT_DIR/ca.pem" ]]; then
    echo "Base certs already present in $BASE_CERT_DIR"
    return
  fi

  echo "Generating base server certs in $BASE_CERT_DIR"
  openssl genrsa -out "$BASE_CERT_DIR/ca.key" 4096
  openssl req -x509 -new -nodes -key "$BASE_CERT_DIR/ca.key" -sha256 -days 3650 -subj "/CN=MQBridge Test CA" -out "$BASE_CERT_DIR/ca.pem"

  openssl genrsa -out "$BASE_CERT_DIR/server.key" 4096
  openssl req -new -key "$BASE_CERT_DIR/server.key" -subj "/CN=localhost" -out "$BASE_CERT_DIR/server.csr"

  cat > "$BASE_CERT_DIR/openssl.cnf" <<'EOF'
[ req ]
distinguished_name = req_distinguished_name
req_extensions = v3_req

[ req_distinguished_name ]

[ v3_req ]
subjectAltName = @alt_names

[ alt_names ]
DNS.1 = localhost
IP.1 = 127.0.0.1
EOF

  openssl x509 -req -in "$BASE_CERT_DIR/server.csr" -CA "$BASE_CERT_DIR/ca.pem" -CAkey "$BASE_CERT_DIR/ca.key" -CAcreateserial -out "$BASE_CERT_DIR/server.crt" -days 3650 -sha256 -extfile "$BASE_CERT_DIR/openssl.cnf" -extensions v3_req
  cat "$BASE_CERT_DIR/server.key" "$BASE_CERT_DIR/server.crt" > "$BASE_CERT_DIR/server.pem"

  # Do NOT create legacy mongo.* names; use server.* exclusively

  set_tree_permissions "$BASE_CERT_DIR"
  # ls -l "$BASE_CERT_DIR"
}

generate_pem_dir() {
  local outdir="$1"
  mkdir -p "$outdir"
  echo "Ensuring base certs and copying server.* to $outdir"
  ensure_base_certs
  cp -a "$BASE_CERT_DIR/ca.pem" "$outdir/" 2>/dev/null || true
  cp -a "$BASE_CERT_DIR/server.crt" "$outdir/" 2>/dev/null || true
  cp -a "$BASE_CERT_DIR/server.key" "$outdir/" 2>/dev/null || true
  cp -a "$BASE_CERT_DIR/server.pem" "$outdir/" 2>/dev/null || true
  set_tree_permissions "$outdir"
  # ls -l "$outdir"
}

generate_ibm_mq_dir() {
  local outdir="$1"
  local label_dir="$outdir/keys/ibmmqkey"
  local trust_dir="$outdir/trust/0"
  local client_repo_stem="$outdir/client"
  local client_repo_db="${client_repo_stem}.kdb"
  local client_repo_p12="$outdir/client.p12"
  chmod 755 "$outdir" "$outdir/keys" "$outdir/trust" "$label_dir" "$trust_dir" 2>/dev/null || true
  mkdir -p "$outdir" "$label_dir" "$trust_dir"
  echo "Ensuring base certs and copying IBM MQ TLS materials to $outdir"
  ensure_base_certs
  cp -a "$BASE_CERT_DIR/ca.pem" "$outdir/" 2>/dev/null || true
  cp -a "$BASE_CERT_DIR/server.crt" "$outdir/" 2>/dev/null || true
  cp -a "$BASE_CERT_DIR/server.key" "$outdir/" 2>/dev/null || true
  cp -a "$BASE_CERT_DIR/server.pem" "$outdir/" 2>/dev/null || true
  cp -a "$BASE_CERT_DIR/server.key" "$label_dir/tls.key" 2>/dev/null || true
  cp -a "$BASE_CERT_DIR/server.crt" "$label_dir/tls.crt" 2>/dev/null || true
  cp -a "$BASE_CERT_DIR/ca.pem" "$label_dir/ca.crt" 2>/dev/null || true
  cp -a "$BASE_CERT_DIR/ca.pem" "$trust_dir/tls.crt" 2>/dev/null || true
  if command -v /opt/mqm/bin/runmqakm >/dev/null 2>&1; then
    rm -f "$client_repo_stem".{kdb,rdb,crl,sth} "$client_repo_p12"
    /opt/mqm/bin/runmqakm -keydb -create -db "$client_repo_db" -pw changeit -type cms -stash
    /opt/mqm/bin/runmqakm -cert -add -db "$client_repo_db" -stashed -label testca -file "$BASE_CERT_DIR/ca.pem" -format ascii -trust enable
    openssl pkcs12 -export -in "$BASE_CERT_DIR/server.crt" -inkey "$BASE_CERT_DIR/server.key" -certfile "$BASE_CERT_DIR/ca.pem" -name ibmmqkey -out "$client_repo_p12" -passout pass:changeit
    /opt/mqm/bin/runmqakm -cert -import -file "$client_repo_p12" -pw changeit -type pkcs12 -target "$client_repo_db" -target_stashed
  else
    echo "runmqakm not found; IBM MQ client key repository not created"
  fi
  set_tree_permissions "$outdir"
}

case "$CMD" in
  pem)
    generate_pem_dir "$OUT_ROOT/pem"
    ;;
  http|grpc|ibm-mq)
    case "$CMD" in
      http) OUT_DIR="$OUT_ROOT/http-certs" ;;
      grpc) OUT_DIR="$OUT_ROOT/grpc-certs" ;;
      ibm-mq) OUT_DIR="$OUT_ROOT/ibm-mq-certs" ;;
    esac
    if [[ "$CMD" == "ibm-mq" ]]; then
      generate_ibm_mq_dir "$OUT_DIR"
    else
      generate_pem_dir "$OUT_DIR"
    fi
    ;;
  *)
    usage
    ;;
esac
