//! Real TLS 1.3 transport configuration (`SSLRequest` -> `'S'`) and RFC 5929
//! `tls-server-end-point` channel-binding digest computation.
//!
//! Zero `unsafe` code; pure-Rust PEM decoding and X.509 ASN.1 DER `signatureAlgorithm` OID
//! parsing (no extra `rustls-pemfile` or ASN.1 crate dependencies).

#![forbid(unsafe_code)]

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read as _};
use std::path::Path;
use std::sync::Arc;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use rustls::ServerConfig;
use rustls_pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
};

use crate::auth::{base64_decode, sha256, sha384, sha512};
use crate::ffi::Result;
#[cfg(unix)]
use crate::shared::O_NONBLOCK;

/// Maximum PEM file size accepted by [`TlsConfig::from_pem_files`] (1 MiB).
const MAX_PEM_BYTES: u64 = 1024 * 1024;

/// TLS 1.3 server configuration and precomputed RFC 5929 `tls-server-end-point` channel-binding
/// digest for `SCRAM-SHA-256-PLUS`.
#[derive(Clone)]
pub struct TlsConfig {
    server_config: Arc<ServerConfig>,
    leaf_cert_der: Arc<[u8]>,
    channel_binding_hash: Arc<[u8]>,
}

impl fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsConfig")
            .field("leaf_cert_der_len", &self.leaf_cert_der.len())
            .field("channel_binding_hash_len", &self.channel_binding_hash.len())
            .finish()
    }
}

impl TlsConfig {
    /// Build a TLS 1.3-only [`TlsConfig`] from PEM-encoded certificate chain and private key bytes.
    ///
    /// Supports `CERTIFICATE`, `PRIVATE KEY` (PKCS#8), `RSA PRIVATE KEY` (PKCS#1), and
    /// `EC PRIVATE KEY` (SEC1) PEM blocks.
    pub fn from_pem_bytes(cert_pem: &[u8], key_pem: &[u8]) -> Result<Self> {
        let certs = parse_cert_chain_pem(cert_pem)?;
        let leaf_cert_der = certs[0].as_ref().to_vec();
        let private_key = parse_private_key_pem(key_pem)?;

        // Use `ring` explicitly so we never panic if another crate enables `aws-lc-rs` without
        // installing a process-global CryptoProvider (and avoid aws-lc-sys cmake/nasm build deps).
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("failed to configure TLS 1.3 protocol versions: {e}"),
                )
            })?
            .with_no_client_auth()
            .with_single_cert(certs, private_key)
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid TLS certificate or private key: {e}"),
                )
            })?;

        Self::from_server_config(Arc::new(server_config), leaf_cert_der)
    }

    /// Build a TLS 1.3-only [`TlsConfig`] by reading PEM certificate and private key files from
    /// disk (regular files only, capped at 1 MiB).
    pub fn from_pem_files(cert_path: impl AsRef<Path>, key_path: impl AsRef<Path>) -> Result<Self> {
        let cert_pem = read_pem_file(cert_path.as_ref())?;
        let key_pem = read_pem_file(key_path.as_ref())?;
        Self::from_pem_bytes(&cert_pem, &key_pem)
    }

    /// Construct a [`TlsConfig`] from an existing [`rustls::ServerConfig`] and the leaf
    /// certificate's DER-encoded bytes (used to derive RFC 5929 `tls-server-end-point` channel
    /// binding for `SCRAM-SHA-256-PLUS`).
    pub fn from_server_config(config: Arc<ServerConfig>, leaf_cert_der: Vec<u8>) -> Result<Self> {
        if leaf_cert_der.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "leaf certificate DER bytes must not be empty",
            )
            .into());
        }
        let channel_binding_hash = rfc5929_tls_server_end_point(&leaf_cert_der);
        Ok(Self {
            server_config: config,
            leaf_cert_der: leaf_cert_der.into(),
            channel_binding_hash: channel_binding_hash.into(),
        })
    }

    /// Underlying `rustls` server configuration.
    pub fn server_config(&self) -> &Arc<ServerConfig> {
        &self.server_config
    }

    /// DER-encoded leaf X.509 certificate bytes.
    pub fn leaf_cert_der(&self) -> &[u8] {
        &self.leaf_cert_der
    }

    /// Precomputed RFC 5929 `tls-server-end-point` channel-binding digest of the leaf certificate.
    pub fn channel_binding_hash(&self) -> &[u8] {
        &self.channel_binding_hash
    }
}

/// Read a regular PEM file safely without blocking on FIFOs or exceeding [`MAX_PEM_BYTES`].
fn read_pem_file(path: &Path) -> io::Result<Vec<u8>> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if meta.len() > MAX_PEM_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} exceeds the 1 MiB PEM limit", path.display()),
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(O_NONBLOCK);
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_PEM_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_PEM_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} exceeds the 1 MiB PEM limit", path.display()),
        ));
    }
    Ok(buf)
}

// ---------------------------------------------------------------------------
// Pure-Rust PEM decoder
// ---------------------------------------------------------------------------

struct PemBlock {
    label: String,
    der: Vec<u8>,
}

fn parse_pem_blocks(input: &[u8]) -> io::Result<Vec<PemBlock>> {
    let text = std::str::from_utf8(input)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "PEM input is not valid UTF-8"))?;

    let mut blocks = Vec::new();
    let mut current_label: Option<String> = None;
    let mut b64 = String::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(label) = current_label.as_deref() {
            if let Some(end_label) = line
                .strip_prefix("-----END ")
                .and_then(|s| s.strip_suffix("-----"))
            {
                if end_label != label {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("mismatched PEM END label: expected {label}, got {end_label}"),
                    ));
                }
                if b64.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("empty PEM block for {label}"),
                    ));
                }
                let der = base64_decode(&b64).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid Base64 inside PEM {label} block"),
                    )
                })?;
                blocks.push(PemBlock {
                    label: label.to_owned(),
                    der,
                });
                current_label = None;
                b64.clear();
            } else {
                // RFC 7468 allows ASCII whitespace inside PEM Base64 payloads.
                for ch in line.chars() {
                    if !ch.is_ascii_whitespace() {
                        b64.push(ch);
                    }
                }
            }
        } else if let Some(label) = line
            .strip_prefix("-----BEGIN ")
            .and_then(|s| s.strip_suffix("-----"))
        {
            if label.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "empty PEM BEGIN label",
                ));
            }
            current_label = Some(label.to_owned());
            b64.clear();
        }
    }

    if let Some(label) = current_label {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unterminated PEM block: missing END {label}"),
        ));
    }

    Ok(blocks)
}

fn parse_cert_chain_pem(cert_pem: &[u8]) -> io::Result<Vec<CertificateDer<'static>>> {
    let blocks = parse_pem_blocks(cert_pem)?;
    let certs: Vec<CertificateDer<'static>> = blocks
        .into_iter()
        .filter(|b| b.label == "CERTIFICATE")
        .map(|b| CertificateDer::from(b.der))
        .collect();
    if certs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no CERTIFICATE PEM blocks found",
        ));
    }
    Ok(certs)
}

fn parse_private_key_pem(key_pem: &[u8]) -> io::Result<PrivateKeyDer<'static>> {
    let blocks = parse_pem_blocks(key_pem)?;
    let mut found: Option<PrivateKeyDer<'static>> = None;
    for block in blocks {
        let key = match block.label.as_str() {
            "PRIVATE KEY" => PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(block.der)),
            "RSA PRIVATE KEY" => PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(block.der)),
            "EC PRIVATE KEY" => PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(block.der)),
            _ => continue,
        };
        if found.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "multiple private keys found in key PEM",
            ));
        }
        found = Some(key);
    }
    found.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "no supported private key PEM block found (expected PRIVATE KEY, RSA PRIVATE KEY, or EC PRIVATE KEY)",
        )
    })
}

// ---------------------------------------------------------------------------
// RFC 5929 `tls-server-end-point` channel binding hash & ASN.1 DER OID parser
// ---------------------------------------------------------------------------

// DER-encoded OID value bytes (without tag 0x06 and length).
const OID_SHA384_WITH_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c];
const OID_SHA512_WITH_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0d];
const OID_ECDSA_WITH_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];
const OID_ECDSA_WITH_SHA512: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x04];
const OID_ID_SHA384: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02];
const OID_ID_SHA512: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03];
const OID_RSASSA_PSS: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0a];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CertHashAlg {
    Sha256,
    Sha384,
    Sha512,
}

/// Compute the RFC 5929 §4.1 `tls-server-end-point` channel-binding hash of `leaf_cert_der`.
///
/// Selects SHA-384 or SHA-512 when the certificate's X.509 `signatureAlgorithm` OID uses SHA-384
/// or SHA-512, and falls back to SHA-256 for SHA-256 / SHA-1 / MD5 and any other algorithm.
pub fn rfc5929_tls_server_end_point(leaf_cert_der: &[u8]) -> Vec<u8> {
    match detect_cert_hash_alg(leaf_cert_der) {
        CertHashAlg::Sha256 => sha256(leaf_cert_der).to_vec(),
        CertHashAlg::Sha384 => sha384(leaf_cert_der).to_vec(),
        CertHashAlg::Sha512 => sha512(leaf_cert_der).to_vec(),
    }
}

fn detect_cert_hash_alg(cert_der: &[u8]) -> CertHashAlg {
    let Some((0x30, cert_body, _)) = read_der_tlv(cert_der) else {
        return CertHashAlg::Sha256;
    };
    // Skip TBSCertificate (SEQUENCE 0x30).
    let Some((0x30, _tbs, rest)) = read_der_tlv(cert_body) else {
        return CertHashAlg::Sha256;
    };
    // Read signatureAlgorithm (AlgorithmIdentifier ::= SEQUENCE { algorithm OID, parameters ANY OPTIONAL }).
    let Some((0x30, alg_body, _)) = read_der_tlv(rest) else {
        return CertHashAlg::Sha256;
    };
    let Some((0x06, oid, params)) = read_der_tlv(alg_body) else {
        return CertHashAlg::Sha256;
    };

    match oid {
        OID_SHA384_WITH_RSA | OID_ECDSA_WITH_SHA384 | OID_ID_SHA384 => CertHashAlg::Sha384,
        OID_SHA512_WITH_RSA | OID_ECDSA_WITH_SHA512 | OID_ID_SHA512 => CertHashAlg::Sha512,
        OID_RSASSA_PSS => detect_rsassa_pss_hash(params).unwrap_or(CertHashAlg::Sha256),
        _ => CertHashAlg::Sha256,
    }
}

/// Inspect RSASSA-PSS-params (`SEQUENCE { [0] EXPLICIT AlgorithmIdentifier OPTIONAL, ... }`) for
/// `id-sha384` or `id-sha512`.
fn detect_rsassa_pss_hash(params: &[u8]) -> Option<CertHashAlg> {
    let (0x30, seq_body, _) = read_der_tlv(params)? else {
        return None;
    };
    let (0xa0, ctx0_body, _) = read_der_tlv(seq_body)? else {
        return None;
    };
    let (0x30, hash_alg_body, _) = read_der_tlv(ctx0_body)? else {
        return None;
    };
    let (0x06, hash_oid, _) = read_der_tlv(hash_alg_body)? else {
        return None;
    };
    match hash_oid {
        OID_ID_SHA384 => Some(CertHashAlg::Sha384),
        OID_ID_SHA512 => Some(CertHashAlg::Sha512),
        _ => Some(CertHashAlg::Sha256),
    }
}

/// Parse one strict DER Tag-Length-Value element, returning `(tag, value, remaining)`.
fn read_der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let &tag = input.first()?;
    let &len_byte = input.get(1)?;
    let (len, header_len) = if len_byte < 0x80 {
        (len_byte as usize, 2usize)
    } else {
        let num_octets = (len_byte & 0x7f) as usize;
        // Reject indefinite length (0) and lengths > 4 bytes (never needed for X.509 certs).
        if num_octets == 0 || num_octets > 4 || input.len() < 2 + num_octets {
            return None;
        }
        // Strict DER: leading octet of long-form length cannot be zero.
        if input[2] == 0 {
            return None;
        }
        let mut len = 0usize;
        for &b in &input[2..2 + num_octets] {
            len = (len << 8) | (b as usize);
        }
        // Strict DER: long form must only be used for lengths >= 128.
        if len < 0x80 {
            return None;
        }
        (len, 2 + num_octets)
    };

    let end = header_len.checked_add(len)?;
    if end > input.len() {
        return None;
    }
    Some((tag, &input[header_len..end], &input[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pem_decoder_rejects_malformed_inputs() {
        assert!(parse_cert_chain_pem(b"not a pem").is_err());
        assert!(
            parse_cert_chain_pem(b"-----BEGIN CERTIFICATE-----\nAAAA\n").is_err(),
            "unterminated block"
        );
        assert!(
            parse_cert_chain_pem(
                b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END PRIVATE KEY-----\n"
            )
            .is_err(),
            "mismatched label"
        );
        assert!(
            parse_cert_chain_pem(
                b"-----BEGIN CERTIFICATE-----\n!!!invalid!!!\n-----END CERTIFICATE-----\n"
            )
            .is_err(),
            "invalid base64"
        );
        assert!(parse_private_key_pem(b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n").is_err());
    }

    #[test]
    fn der_oid_detection_selects_sha256_sha384_sha512() {
        let make_fake_cert = |alg_oid: &[u8]| -> Vec<u8> {
            // AlgorithmIdentifier ::= SEQUENCE { OID }
            let mut alg = vec![0x30, (2 + alg_oid.len()) as u8, 0x06, alg_oid.len() as u8];
            alg.extend_from_slice(alg_oid);
            // TBSCertificate ::= SEQUENCE {} (empty for OID parsing test)
            let tbs = [0x30u8, 0x00];
            // signatureValue ::= BIT STRING {}
            let sig = [0x03u8, 0x01, 0x00];
            let total = tbs.len() + alg.len() + sig.len();
            let mut cert = vec![0x30, total as u8];
            cert.extend_from_slice(&tbs);
            cert.extend_from_slice(&alg);
            cert.extend_from_slice(&sig);
            cert
        };

        let c256 = make_fake_cert(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]); // ecdsa-with-SHA256
        assert_eq!(detect_cert_hash_alg(&c256), CertHashAlg::Sha256);
        assert_eq!(rfc5929_tls_server_end_point(&c256), sha256(&c256).to_vec());

        let c384 = make_fake_cert(OID_ECDSA_WITH_SHA384);
        assert_eq!(detect_cert_hash_alg(&c384), CertHashAlg::Sha384);
        assert_eq!(rfc5929_tls_server_end_point(&c384), sha384(&c384).to_vec());

        let c512 = make_fake_cert(OID_SHA512_WITH_RSA);
        assert_eq!(detect_cert_hash_alg(&c512), CertHashAlg::Sha512);
        assert_eq!(rfc5929_tls_server_end_point(&c512), sha512(&c512).to_vec());

        // Malformed DER gracefully falls back to SHA-256.
        assert_eq!(detect_cert_hash_alg(b"garbage"), CertHashAlg::Sha256);
        assert_eq!(
            rfc5929_tls_server_end_point(b"garbage"),
            sha256(b"garbage").to_vec()
        );
    }

    #[test]
    fn rcgen_self_signed_ecdsa_p256_and_p384_load_and_hash() {
        // Explicit ECDSA P-256 (ecdsa-with-SHA256 -> 32-byte SHA-256 hash)
        let key256 = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("p256 key");
        let params256 =
            rcgen::CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .expect("params256");
        let cert256 = params256.self_signed(&key256).expect("sign p256");
        let tls256 = TlsConfig::from_pem_bytes(
            cert256.pem().as_bytes(),
            key256.serialize_pem().as_bytes(),
        )
        .expect("load p256 pem");
        assert_eq!(tls256.channel_binding_hash().len(), 32);
        assert_eq!(
            tls256.channel_binding_hash(),
            sha256(cert256.der().as_ref()).as_slice()
        );

        // ECDSA P-384 (rcgen 0.14 default: ecdsa-with-SHA384 -> 48-byte SHA-384 hash)
        let ck384 = rcgen::generate_simple_self_signed(vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
        ])
        .expect("generate p384 cert");
        let tls384 = TlsConfig::from_pem_bytes(
            ck384.cert.pem().as_bytes(),
            ck384.signing_key.serialize_pem().as_bytes(),
        )
        .expect("load p384 pem");
        assert_eq!(tls384.channel_binding_hash().len(), 48);
        assert_eq!(
            tls384.channel_binding_hash(),
            sha384(ck384.cert.der().as_ref()).as_slice()
        );
    }
}
