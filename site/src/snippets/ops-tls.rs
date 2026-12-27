use bloodgres::{AuthMode, Server, TlsConfig};

let server = Server::open_builder("data/bloodgres")
    .auth_mode(AuthMode::ScramSha256Plus)
    .tls(TlsConfig::from_pem_files("certs/server.crt", "certs/server.key")?)
    .require_tls(true) // refuse unencrypted TCP startups
    .role_auth(true)   // check passwords against the roles in pg_authid
    .build()?;

// sslmode=require, plus channel binding so the password proof is tied to this TLS session.
let url = format!("{}&channel_binding=require", server.tls_url("app"));
