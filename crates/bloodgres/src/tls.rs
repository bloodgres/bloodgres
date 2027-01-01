//! Real TLS 1.3 transport configuration (`SSLRequest` -> `'S'`) and RFC 5929
//! `tls-server-end-point` channel-binding digest computation.
//!
//! Zero `unsafe` code; pure-Rust PEM decoding and X.509 ASN.1 DER `signatureAlgorithm` OID
//! parsing (no extra `rustls-pemfile` or ASN.1 crate dependencies).

#![forbid(unsafe_code)]

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::Arc;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

use rustls::ServerConfig;
use rustls_pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
};

use crate::auth::{base64_decode, sha224, sha256, sha384, sha512, zeroize_bytes};
use crate::ffi::Result;
#[cfg(unix)]
use crate::shared::O_NONBLOCK;

/// Maximum PEM file size accepted by [`TlsConfig::from_pem_files`] (1 MiB).
const MAX_PEM_BYTES: u64 = 1024 * 1024;

/// TLS 1.3 server configuration and optional precomputed RFC 5929 `tls-server-end-point`
/// channel-binding digest for `SCRAM-SHA-256-PLUS`.
#[derive(Clone)]
pub struct TlsConfig {
    server_config: Arc<ServerConfig>,
    leaf_cert_der: Arc<[u8]>,
    channel_binding_hash: Option<Arc<[u8]>>,
}

impl fmt::Debug for TlsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsConfig")
            .field("leaf_cert_der_len", &self.leaf_cert_der.len())
            .field(
                "channel_binding_hash_len",
                &self.channel_binding_hash.as_ref().map(|h| h.len()),
            )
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
    ///
    /// On Unix, rejects private key files that are readable, writable, or executable by group or
    /// others (`mode & 0o077 != 0`, matching OpenSSH and PostgreSQL).
    pub fn from_pem_files(cert_path: impl AsRef<Path>, key_path: impl AsRef<Path>) -> Result<Self> {
        let cert_pem = read_pem_file(cert_path.as_ref(), false)?;
        let mut key_pem = read_pem_file(key_path.as_ref(), true)?;
        let res = Self::from_pem_bytes(&cert_pem, &key_pem);
        zeroize_bytes(&mut key_pem);
        res
    }

    /// Construct a [`TlsConfig`] from an existing [`rustls::ServerConfig`] and the leaf
    /// certificate's DER-encoded bytes (used to derive RFC 5929 `tls-server-end-point` channel
    /// binding for `SCRAM-SHA-256-PLUS`).
    ///
    /// # Caller Contract
    /// - `config` should restrict protocol versions appropriately (e.g. `&[&rustls::version::TLS13]`
    ///   for TLS 1.3-only operation; [`Self::from_pem_bytes`] and [`Self::from_pem_files`] enforce
    ///   TLS 1.3 automatically).
    /// - `leaf_cert_der` **must** be the exact DER-encoded leaf X.509 certificate presented by
    ///   `config`; passing a mismatched certificate will cause `SCRAM-SHA-256-PLUS` channel-binding
    ///   verification to fail for honest clients.
    pub fn from_server_config(config: Arc<ServerConfig>, leaf_cert_der: Vec<u8>) -> Result<Self> {
        if leaf_cert_der.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "leaf certificate DER bytes must not be empty",
            )
            .into());
        }
        // Basic structural validation: an X.509 certificate DER MUST be an outer SEQUENCE (0x30)
        // covering the entire buffer cleanly.
        match read_der_tlv(&leaf_cert_der) {
            Some((0x30, _, [])) => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "leaf certificate DER is not a valid ASN.1 SEQUENCE",
                )
                .into());
            }
        }
        let channel_binding_hash = rfc5929_tls_server_end_point(&leaf_cert_der).map(Arc::from);
        Ok(Self {
            server_config: config,
            leaf_cert_der: leaf_cert_der.into(),
            channel_binding_hash,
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

    /// Precomputed RFC 5929 `tls-server-end-point` channel-binding digest of the leaf certificate,
    /// or `None` if the certificate uses a signature algorithm with no defined RFC 5929 digest
    /// (such as Ed25519).
    pub fn channel_binding_hash(&self) -> Option<&[u8]> {
        self.channel_binding_hash.as_deref()
    }
}

/// Read a regular PEM file safely without blocking on FIFOs or exceeding [`MAX_PEM_BYTES`].
/// When `strict_key_perms` is true on Unix, refuses group/world-accessible private keys.
fn read_pem_file(path: &Path, strict_key_perms: bool) -> io::Result<Vec<u8>> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(O_NONBLOCK);
    let file = opts.open(path)?;
    let fd_meta = file.metadata()?;
    if !fd_meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    #[cfg(unix)]
    if strict_key_perms && (fd_meta.mode() & 0o077) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "private key file {} has overly permissive mode {:04o} (must not be group/world accessible, e.g. chmod 0600)",
                path.display(),
                fd_meta.mode() & 0o777,
            ),
        ));
    }
    #[cfg(not(unix))]
    let _ = strict_key_perms;

    read_pem_bounded(file, fd_meta.len())
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

/// Read at most [`MAX_PEM_BYTES`] from `reader`. `reported_len` comes from `fstat` and is only a
/// hint: the file may have been replaced or grown since it was checked, so it never sizes the
/// allocation past the limit, and bytes past the limit are an error rather than a truncation.
///
/// The buffer is allocated once and wiped on every error, so no stray copy of a private key is left
/// on the heap by a reallocation or a failed read.
fn read_pem_bounded(mut reader: impl io::Read, reported_len: u64) -> io::Result<Vec<u8>> {
    if reported_len > MAX_PEM_BYTES {
        return Err(pem_too_large());
    }
    // One spare byte distinguishes "exactly the limit" from "past the limit".
    let mut buf = vec![0u8; MAX_PEM_BYTES as usize + 1];
    let mut len = 0usize;
    while len < buf.len() {
        match reader.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                zeroize_bytes(&mut buf);
                return Err(e);
            }
        }
    }
    if len as u64 > MAX_PEM_BYTES {
        zeroize_bytes(&mut buf);
        return Err(pem_too_large());
    }
    buf.truncate(len);
    Ok(buf)
}

fn pem_too_large() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "file exceeds the 1 MiB PEM limit")
}

// ---------------------------------------------------------------------------
// Pure-Rust PEM decoder
// ---------------------------------------------------------------------------

struct PemBlock {
    label: String,
    der: Vec<u8>,
}

impl Drop for PemBlock {
    fn drop(&mut self) {
        // May hold a private key. Empty once the DER has been moved out with `take_der`.
        zeroize_bytes(&mut self.der);
    }
}

impl PemBlock {
    fn take_der(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.der)
    }
}

/// Base64 text of the PEM block being read, wiped when dropped on any path.
struct Base64Text(Vec<u8>);

impl Base64Text {
    fn clear(&mut self) {
        zeroize_bytes(&mut self.0);
        self.0.clear();
    }
}

impl Drop for Base64Text {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

fn parse_pem_blocks(input: &[u8]) -> io::Result<Vec<PemBlock>> {
    let text = std::str::from_utf8(input)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "PEM input is not valid UTF-8"))?;

    let mut blocks = Vec::new();
    let mut current_label: Option<String> = None;
    // No block is longer than the whole input, so this never reallocates.
    let mut b64 = Base64Text(Vec::with_capacity(input.len()));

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
                if b64.0.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("empty PEM block for {label}"),
                    ));
                }
                let text = std::str::from_utf8(&b64.0).unwrap_or("?");
                let der = base64_decode(text).ok_or_else(|| {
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
                b64.0
                    .extend(line.bytes().filter(|b| !b.is_ascii_whitespace()));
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
        .map(|mut b| CertificateDer::from(b.take_der()))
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
    // Blocks stay in their wiping `PemBlock` until exactly one key is known to be wanted, so a
    // rejected key file is wiped too.
    let mut keys = blocks.into_iter().filter(|b| {
        matches!(
            b.label.as_str(),
            "PRIVATE KEY" | "RSA PRIVATE KEY" | "EC PRIVATE KEY"
        )
    });
    let found = keys.next();
    if keys.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "multiple private keys found in key PEM",
        ));
    }
    let key = found.map(|mut block| {
        let der = block.take_der();
        match block.label.as_str() {
            "RSA PRIVATE KEY" => PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(der)),
            "EC PRIVATE KEY" => PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(der)),
            _ => PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der)),
        }
    });
    key.ok_or_else(|| {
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
const OID_MD5_WITH_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x04];
const OID_ID_MD5: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x05];
const OID_SHA1_WITH_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x05];
const OID_ECDSA_WITH_SHA1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x01];
const OID_ID_SHA1: &[u8] = &[0x2b, 0x0e, 0x03, 0x02, 0x1a];

const OID_SHA224_WITH_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0e];
const OID_ECDSA_WITH_SHA224: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x01];
const OID_ID_SHA224: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x04];

const OID_SHA256_WITH_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
const OID_ECDSA_WITH_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const OID_ID_SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];

const OID_SHA384_WITH_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c];
const OID_ECDSA_WITH_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];
const OID_ID_SHA384: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02];

const OID_SHA512_WITH_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0d];
const OID_ECDSA_WITH_SHA512: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x04];
const OID_ID_SHA512: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03];

const OID_RSASSA_PSS: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0a];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CertHashAlg {
    Sha224,
    Sha256,
    Sha384,
    Sha512,
}

/// Compute the RFC 5929 §4.1 `tls-server-end-point` channel-binding hash of `leaf_cert_der`.
///
/// Maps MD5 and SHA-1 to SHA-256 (per RFC 5929 §4.1), preserves SHA-224 / SHA-256 / SHA-384 /
/// SHA-512, inspects `RSASSA-PSS` hash parameters, and returns `None` for signature algorithms
/// without a defined RFC 5929 hash (such as Ed25519, Ed448, SHA-3, or malformed DER).
pub fn rfc5929_tls_server_end_point(leaf_cert_der: &[u8]) -> Option<Vec<u8>> {
    match detect_cert_hash_alg(leaf_cert_der)? {
        CertHashAlg::Sha224 => Some(sha224(leaf_cert_der).to_vec()),
        CertHashAlg::Sha256 => Some(sha256(leaf_cert_der).to_vec()),
        CertHashAlg::Sha384 => Some(sha384(leaf_cert_der).to_vec()),
        CertHashAlg::Sha512 => Some(sha512(leaf_cert_der).to_vec()),
    }
}

fn detect_cert_hash_alg(cert_der: &[u8]) -> Option<CertHashAlg> {
    let (0x30, cert_body, rem) = read_der_tlv(cert_der)? else {
        return None;
    };
    if !rem.is_empty() {
        return None;
    }
    // Skip TBSCertificate (SEQUENCE 0x30).
    let (0x30, _tbs, rest) = read_der_tlv(cert_body)? else {
        return None;
    };
    // Read outer Certificate.signatureAlgorithm (AlgorithmIdentifier ::= SEQUENCE { algorithm OID, ... }).
    let (0x30, alg_body, _) = read_der_tlv(rest)? else {
        return None;
    };
    let (0x06, oid, params) = read_der_tlv(alg_body)? else {
        return None;
    };

    match oid {
        // RFC 5929 §4.1: MD5 and SHA-1 upgrade to SHA-256.
        OID_MD5_WITH_RSA
        | OID_ID_MD5
        | OID_SHA1_WITH_RSA
        | OID_ECDSA_WITH_SHA1
        | OID_ID_SHA1
        | OID_SHA256_WITH_RSA
        | OID_ECDSA_WITH_SHA256
        | OID_ID_SHA256 => Some(CertHashAlg::Sha256),
        OID_SHA224_WITH_RSA | OID_ECDSA_WITH_SHA224 | OID_ID_SHA224 => Some(CertHashAlg::Sha224),
        OID_SHA384_WITH_RSA | OID_ECDSA_WITH_SHA384 | OID_ID_SHA384 => Some(CertHashAlg::Sha384),
        OID_SHA512_WITH_RSA | OID_ECDSA_WITH_SHA512 | OID_ID_SHA512 => Some(CertHashAlg::Sha512),
        OID_RSASSA_PSS => detect_rsassa_pss_hash(params),
        // Unknown / pure signature algorithms (e.g. Ed25519, Ed448, SHA-3): no RFC 5929 digest.
        _ => None,
    }
}

/// Inspect RSASSA-PSS-params (`SEQUENCE { [0] EXPLICIT AlgorithmIdentifier OPTIONAL, ... }`).
/// Per RFC 4055 §3.1, if `hashAlgorithm` (`[0]`) is omitted, the default is SHA-1 -> SHA-256.
fn detect_rsassa_pss_hash(params: &[u8]) -> Option<CertHashAlg> {
    if params.is_empty() {
        return Some(CertHashAlg::Sha256);
    }
    let (0x30, seq_body, _) = read_der_tlv(params)? else {
        return None;
    };
    if seq_body.is_empty() {
        return Some(CertHashAlg::Sha256);
    }
    let (tag, elem_body, _) = read_der_tlv(seq_body)?;
    if tag != 0xa0 {
        // `[0]` omitted -> default SHA-1 -> upgraded to SHA-256 per RFC 5929 §4.1.
        return Some(CertHashAlg::Sha256);
    }
    let (0x30, hash_alg_body, _) = read_der_tlv(elem_body)? else {
        return None;
    };
    let (0x06, hash_oid, _) = read_der_tlv(hash_alg_body)? else {
        return None;
    };
    match hash_oid {
        OID_ID_SHA1 | OID_ID_SHA256 => Some(CertHashAlg::Sha256),
        OID_ID_SHA224 => Some(CertHashAlg::Sha224),
        OID_ID_SHA384 => Some(CertHashAlg::Sha384),
        OID_ID_SHA512 => Some(CertHashAlg::Sha512),
        _ => None,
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
        assert!(
            parse_private_key_pem(
                b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n"
            )
            .is_err()
        );
    }

    #[test]
    fn pem_reads_are_bounded_whatever_length_was_reported() {
        /// A file that lied to `fstat`: it reported few bytes and then never ends.
        struct Endless {
            served: u64,
        }
        impl io::Read for Endless {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                buf.fill(b'A');
                self.served += buf.len() as u64;
                Ok(buf.len())
            }
        }
        let mut endless = Endless { served: 0 };
        let err = read_pem_bounded(&mut endless, 10).expect_err("must stop at the limit");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(endless.served, MAX_PEM_BYTES + 1);

        // A huge reported length is refused without allocating for it or reading anything.
        let mut endless = Endless { served: 0 };
        let err = read_pem_bounded(&mut endless, u64::MAX).expect_err("must refuse");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(endless.served, 0);

        // Exactly the limit is accepted, and a file shorter than reported keeps its real length.
        let exact = vec![b'B'; MAX_PEM_BYTES as usize];
        assert_eq!(read_pem_bounded(&exact[..], MAX_PEM_BYTES).expect("exact"), exact);
        assert_eq!(read_pem_bounded(&b"abc"[..], 500).expect("short"), b"abc");

        struct Broken;
        impl io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("disk error"))
            }
        }
        assert!(read_pem_bounded(Broken, 10).is_err());
    }

    #[test]
    fn a_key_file_with_two_keys_is_refused() {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .expect("key")
            .serialize_pem();
        assert!(parse_private_key_pem(key.as_bytes()).is_ok());
        let two = format!("{key}{key}");
        let err = parse_private_key_pem(two.as_bytes()).expect_err("two keys");
        assert!(err.to_string().contains("multiple private keys"), "{err}");
    }

    #[test]
    fn der_oid_detection_maps_supported_and_returns_none_for_unsupported() {
        let make_fake_cert = |alg_oid: &[u8]| -> Vec<u8> {
            let mut alg = vec![0x30, (2 + alg_oid.len()) as u8, 0x06, alg_oid.len() as u8];
            alg.extend_from_slice(alg_oid);
            let tbs = [0x30u8, 0x00];
            let sig = [0x03u8, 0x01, 0x00];
            let total = tbs.len() + alg.len() + sig.len();
            let mut cert = vec![0x30, total as u8];
            cert.extend_from_slice(&tbs);
            cert.extend_from_slice(&alg);
            cert.extend_from_slice(&sig);
            cert
        };

        // MD5 and SHA-1 upgrade to SHA-256
        let cmd5 = make_fake_cert(OID_MD5_WITH_RSA);
        assert_eq!(detect_cert_hash_alg(&cmd5), Some(CertHashAlg::Sha256));
        let csha1 = make_fake_cert(OID_SHA1_WITH_RSA);
        assert_eq!(detect_cert_hash_alg(&csha1), Some(CertHashAlg::Sha256));

        // SHA-224
        let c224 = make_fake_cert(OID_ECDSA_WITH_SHA224);
        assert_eq!(detect_cert_hash_alg(&c224), Some(CertHashAlg::Sha224));
        assert_eq!(
            rfc5929_tls_server_end_point(&c224),
            Some(sha224(&c224).to_vec())
        );

        // SHA-256
        let c256 = make_fake_cert(OID_ECDSA_WITH_SHA256);
        assert_eq!(detect_cert_hash_alg(&c256), Some(CertHashAlg::Sha256));
        assert_eq!(
            rfc5929_tls_server_end_point(&c256),
            Some(sha256(&c256).to_vec())
        );

        // SHA-384
        let c384 = make_fake_cert(OID_ECDSA_WITH_SHA384);
        assert_eq!(detect_cert_hash_alg(&c384), Some(CertHashAlg::Sha384));
        assert_eq!(
            rfc5929_tls_server_end_point(&c384),
            Some(sha384(&c384).to_vec())
        );

        // SHA-512
        let c512 = make_fake_cert(OID_SHA512_WITH_RSA);
        assert_eq!(detect_cert_hash_alg(&c512), Some(CertHashAlg::Sha512));
        assert_eq!(
            rfc5929_tls_server_end_point(&c512),
            Some(sha512(&c512).to_vec())
        );

        // Ed25519 (1.3.101.112 -> 0x2b 0x65 0x70) and malformed DER return None!
        let ced25519 = make_fake_cert(&[0x2b, 0x65, 0x70]);
        assert_eq!(detect_cert_hash_alg(&ced25519), None);
        assert_eq!(rfc5929_tls_server_end_point(&ced25519), None);

        assert_eq!(detect_cert_hash_alg(b"garbage"), None);
        assert_eq!(rfc5929_tls_server_end_point(b"garbage"), None);
    }

    #[test]
    fn rcgen_self_signed_p256_p384_and_ed25519_load_and_hash() {
        // Explicit ECDSA P-256 (ecdsa-with-SHA256 -> Some(32-byte SHA-256))
        let key256 =
            rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("p256 key");
        let params256 =
            rcgen::CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .expect("params256");
        let cert256 = params256.self_signed(&key256).expect("sign p256");
        let tls256 = TlsConfig::from_pem_bytes(
            cert256.pem().as_bytes(),
            key256.serialize_pem().as_bytes(),
        )
        .expect("load p256 pem");
        assert_eq!(
            tls256.channel_binding_hash(),
            Some(sha256(cert256.der().as_ref()).as_slice())
        );

        // ECDSA P-384 (rcgen 0.14 default: ecdsa-with-SHA384 -> Some(48-byte SHA-384))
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
        assert_eq!(
            tls384.channel_binding_hash(),
            Some(sha384(ck384.cert.der().as_ref()).as_slice())
        );

        // Ed25519 (M4): loads cleanly for TLS 1.3, channel_binding_hash() is None!
        let key_ed = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).expect("ed25519 key");
        let params_ed =
            rcgen::CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .expect("params_ed");
        let cert_ed = params_ed.self_signed(&key_ed).expect("sign ed25519");
        let tls_ed = TlsConfig::from_pem_bytes(
            cert_ed.pem().as_bytes(),
            key_ed.serialize_pem().as_bytes(),
        )
        .expect("load ed25519 pem");
        assert_eq!(tls_ed.channel_binding_hash(), None);
    }

    #[cfg(unix)]
    #[test]
    fn from_pem_files_rejects_group_or_world_readable_private_key() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("bloodgres-tls-perm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");

        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("cert");
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        fs::write(&cert_path, ck.cert.pem()).expect("write cert");
        fs::write(&key_path, ck.signing_key.serialize_pem()).expect("write key");

        // 0644 private key MUST be rejected with PermissionDenied (L5).
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        let err = TlsConfig::from_pem_files(&cert_path, &key_path).unwrap_err();
        assert!(
            matches!(err, crate::Error::Io(ref e) if e.kind() == io::ErrorKind::PermissionDenied),
            "expected PermissionDenied, got {err:?}"
        );

        // 0600 private key succeeds.
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
        assert!(TlsConfig::from_pem_files(&cert_path, &key_path).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }
}
