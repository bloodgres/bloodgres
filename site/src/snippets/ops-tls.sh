# A certificate for the server. Self-signed here; use your own CA in production.
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 365 \
  -subj "/CN=localhost" -addext "subjectAltName=DNS:localhost,IP:127.0.0.1" \
  -keyout server.key -out server.crt

# TLS 1.3, plaintext refused, SCRAM-SHA-256-PLUS with channel binding required.
bloodgres serve --dir ./data/bloodgres --db app \
  --auth=scram-sha-256-plus --tls-cert=server.crt --tls-key=server.key --require-tls \
  --ready-file /tmp/bg.env &
while [ ! -s /tmp/bg.env ]; do sleep 0.05; done

# The ready file now has TLS_URL (sslmode=require) in place of TCP_URL.
TLS_URL="$(sed -n 's/^TLS_URL=//p' /tmp/bg.env)"
psql "$TLS_URL&channel_binding=require&sslrootcert=server.crt&sslmode=verify-full" -c '\conninfo'
#  SSL connection (protocol: TLSv1.3, cipher: TLS_AES_256_GCM_SHA384, compression: off)
