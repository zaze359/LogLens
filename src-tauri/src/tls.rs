//! Built-in TLS termination for the capture proxy.
//!
//! The built-in proxy is a TCP relay by default: HTTPS stays encrypted and only the
//! `CONNECT` target, SNI, timing and byte counts are recorded. This module supplies the
//! other half — a runtime certificate authority plus the rustls configuration needed to
//! *terminate* TLS for domains the user explicitly whitelisted, so the same recording code
//! that handles cleartext HTTP can see decrypted requests.
//!
//! What this does **not** change: the device still has to trust our CA. A release build
//! without `debug-overrides`, a device without root, or a `CertificatePinner` will refuse
//! the handshake exactly as it refuses mitmproxy's certificate. The tool cannot fix that,
//! and pretending otherwise would be a lie in the UI.
//!
//! Two deliberate limits, both visible in the request table rather than silent:
//!
//! * ALPN advertises `http/1.1` only. OkHttp downgrades without complaint, which keeps the
//!   parser small; HTTP/2-only endpoints stay on the metadata path.
//! * A `101 Switching Protocols` upgrade is recorded and then closed — relaying the bytes
//!   that follow would need two concurrent directions over one TLS stream.

use std::collections::HashMap;
use std::fs;
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::client::ClientConnection;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::server::{ClientHello, ResolvesServerCert, ServerConnection};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, RootCertStore, ServerConfig, StreamOwned};

/// Leaf certificates are re-signed on demand; the CA is the only thing that survives a restart.
const CA_CERT: &str = "ca.pem";
const CA_DER: &str = "ca.der";
const CA_KEY: &str = "ca-key.pem";
const CA_COMMON_NAME: &str = "LogLens MITM CA";
/// Long enough that a capture session started today never fails on a stale cert, short
/// enough that a leaked key ages out. 397 days also stays clear of the 825-day ceiling
/// that certificate consumers apply to longer-lived chain elements.
const LEAF_DAYS: i64 = 397;
const CA_DAYS: i64 = 3650;

/// Runtime CA: persisted once, then used to sign a leaf certificate per visited host.
///
/// `Issuer` carries the CA's subject and key but not its certificate; the certificate the
/// device installed is kept separately so leaves can send the full chain.
pub struct CertAuthority {
    issuer: Issuer<'static, KeyPair>,
    ca_der: CertificateDer<'static>,
    ca_pem: String,
    leaves: Mutex<HashMap<String, Arc<CertifiedKey>>>,
}

impl CertAuthority {
    /// Load the CA from `dir`, or create it there on first use.
    ///
    /// A partially written directory (cert without key, unreadable key) is regenerated
    /// instead of failing the capture: the worst case is that the user has to install the
    /// new certificate again, while failing here would leave them with no explanation.
    pub fn load_or_create(dir: &Path) -> Result<Self, String> {
        let cert_path = dir.join(CA_CERT);
        let der_path = dir.join(CA_DER);
        let key_path = dir.join(CA_KEY);

        if let (Ok(pem), Ok(der), Ok(key_pem)) = (
            fs::read_to_string(&cert_path),
            fs::read(&der_path),
            fs::read_to_string(&key_path),
        ) {
            if let Ok(key) = KeyPair::from_pem(&key_pem) {
                if !der.is_empty() {
                    return Ok(Self {
                        issuer: Issuer::new(ca_params()?, key),
                        ca_der: CertificateDer::from(der),
                        ca_pem: pem,
                        leaves: Mutex::new(HashMap::new()),
                    });
                }
            }
        }

        let key = KeyPair::generate().map_err(|e| format!("生成 CA 私钥失败: {e}"))?;
        let cert = ca_params()?
            .self_signed(&key)
            .map_err(|e| format!("签发 CA 证书失败: {e}"))?;
        let ca_pem = cert.pem();
        let ca_der = cert.der().clone();
        let key_pem = key.serialize_pem();

        fs::create_dir_all(dir).map_err(|e| format!("创建证书目录 {} 失败: {e}", dir.display()))?;
        fs::write(&cert_path, &ca_pem).map_err(|e| format!("写入 CA 证书失败: {e}"))?;
        fs::write(&der_path, ca_der.as_ref()).map_err(|e| format!("写入 CA DER 失败: {e}"))?;
        fs::write(&key_path, &key_pem).map_err(|e| format!("写入 CA 私钥失败: {e}"))?;
        // The private key is the only secret here: make it owner-readable only, and ignore
        // the failure — a FAT/exFAT volume has no POSIX modes, and the capture still works.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
        }

        Ok(Self {
            issuer: Issuer::new(ca_params()?, key),
            ca_der,
            ca_pem,
            leaves: Mutex::new(HashMap::new()),
        })
    }

    pub fn ca_pem(&self) -> &str {
        &self.ca_pem
    }

    /// The CA DER, for tests that need a client which trusts this authority.
    #[cfg(test)]
    pub fn ca_der(&self) -> CertificateDer<'static> {
        self.ca_der.clone()
    }

    /// Leaf certificate for `host`, signed by the CA and cached for the session.
    ///
    /// Android matches on `subjectAltName` and ignores CN, so the SAN is the only thing that
    /// decides whether this certificate covers the host; `serverAuth` and `CA:FALSE` are what
    /// keep it a leaf instead of a second authority.
    pub fn leaf_for(&self, host: &str) -> Result<Arc<CertifiedKey>, String> {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return Err("证书请求缺少主机名".to_string());
        }
        if let Ok(leaves) = self.leaves.lock() {
            if let Some(hit) = leaves.get(&host) {
                return Ok(hit.clone());
            }
        }

        let key = KeyPair::generate().map_err(|e| format!("生成叶子私钥失败: {e}"))?;
        let mut params = CertificateParams::new(vec![host.clone()])
            .map_err(|e| format!("构造证书参数失败: {e}"))?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, host.clone());
        params.is_ca = IsCa::ExplicitNoCa;
        params.use_authority_key_identifier_extension = true;
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        let (not_before, not_after) = validity(LEAF_DAYS);
        params.not_before = not_before;
        params.not_after = not_after;

        let cert = params
            .signed_by(&key, &self.issuer)
            .map_err(|e| format!("签发 {host} 证书失败: {e}"))?;
        let chain = vec![cert.der().clone(), self.ca_der.clone()];
        let signing_key = rustls::crypto::ring::sign::any_supported_type(&PrivateKeyDer::Pkcs8(
            PrivatePkcs8KeyDer::from(key.serialize_der()),
        ))
        .map_err(|e| format!("加载叶子私钥失败: {e}"))?;
        let certified = Arc::new(CertifiedKey::new(chain, signing_key));

        if let Ok(mut leaves) = self.leaves.lock() {
            // A whitelist makes this map small; clearing wholesale is cheaper than tracking
            // recency, and a re-sign costs about a millisecond.
            if leaves.len() >= 256 {
                leaves.clear();
            }
            leaves.insert(host, certified.clone());
        }
        Ok(certified)
    }

    /// Server configuration for a decrypted tunnel.
    ///
    /// `fallback` covers the no-SNI case: clients that dial an IP address omit SNI entirely
    /// (RFC 6066), so a resolver keyed on SNI alone would fail the handshake and cut a tunnel
    /// that a plain relay would have carried. The fallback is the CONNECT target, which for
    /// those clients *is* the address they will validate against.
    pub fn server_config_for(self: &Arc<Self>, fallback: Option<&str>) -> Arc<ServerConfig> {
        let mut config = ServerConfig::builder()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(LeafResolver {
                ca: self.clone(),
                fallback: fallback.map(str::to_string),
            }));
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(config)
    }
}

/// Picks the leaf certificate from the SNI the client sent.
struct LeafResolver {
    ca: Arc<CertAuthority>,
    /// Signed for when the ClientHello carries no `server_name` extension.
    fallback: Option<String>,
}

impl std::fmt::Debug for LeafResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LeafResolver")
    }
}

impl ResolvesServerCert for LeafResolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let host = hello
            .server_name()
            .map(str::to_string)
            .or_else(|| self.fallback.clone())?;
        self.ca.leaf_for(&host).ok()
    }
}

fn ca_params() -> Result<CertificateParams, String> {
    let mut params = CertificateParams::new(Vec::<String>::new())
        .map_err(|e| format!("构造 CA 参数失败: {e}"))?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, CA_COMMON_NAME);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let (not_before, not_after) = validity(CA_DAYS);
    params.not_before = not_before;
    params.not_after = not_after;
    Ok(params)
}

/// `(not_before, not_after)` around now: one day of slack for a device clock that runs
/// slightly behind, then `days` of validity.
fn validity(days: i64) -> (time::OffsetDateTime, time::OffsetDateTime) {
    let now = time::OffsetDateTime::now_utc();
    (
        now - time::Duration::days(1),
        now + time::Duration::days(days),
    )
}

/// Upstream TLS client: verify against the Mozilla root set that ships with the binary.
///
/// Vendored roots keep `cargo build --offline` working and keep the result independent of
/// what the host happens to trust. A private/internal CA therefore needs its own entry —
/// which is honest, because silently trusting the OS store would also trust a corporate
/// interception proxy.
pub fn client_config() -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());
    let mut config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

/// Dial `host:port` and complete a TLS handshake as a client.
pub fn connect(
    host: &str,
    port: u16,
    config: &Arc<ClientConfig>,
) -> Result<StreamOwned<ClientConnection, TcpStream>, String> {
    let tcp =
        TcpStream::connect((host, port)).map_err(|e| format!("连接 {host}:{port} 失败: {e}"))?;
    tcp.set_read_timeout(Some(Duration::from_secs(20))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(10))).ok();
    let name =
        ServerName::try_from(host.to_string()).map_err(|_| format!("上游主机名不合法: {host}"))?;
    let conn = ClientConnection::new(config.clone(), name)
        .map_err(|e| format!("初始化上游 TLS 失败: {e}"))?;
    Ok(StreamOwned::new(conn, tcp))
}

/// Wrap an accepted client stream in our server-side TLS.
///
/// Generic over the transport so the caller can hand in a [`crate::proxy::Prefixed`]
/// wrapper that replays the already-sniffed `ClientHello` before the real socket bytes.
pub fn accept<T: std::io::Read + std::io::Write>(
    client: T,
    config: &Arc<ServerConfig>,
) -> Result<StreamOwned<ServerConnection, T>, String> {
    let conn =
        ServerConnection::new(config.clone()).map_err(|e| format!("初始化服务端 TLS 失败: {e}"))?;
    Ok(StreamOwned::new(conn, client))
}

/// Does `host` fall under one of the whitelisted patterns?
///
/// `*` alone means "every host" — safe only because the caller gates decryption on the
/// client's own ALPN offer (see `proxy::decrypt_decision`): clients that do not advertise
/// HTTP/1.1 are relayed, not terminated.
///
/// Otherwise: exact match, or a `*.` prefix that covers one or more labels but **not** the
/// bare domain — `*.example.com` matches `api.example.com` and `a.b.example.com`, never
/// `example.com` itself. Being stricter here is safer; a mistaken match decrypts traffic the
/// user did not ask to see.
pub fn decrypt_for(host: &str, patterns: &[String]) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    patterns.iter().any(|pattern| {
        let pattern = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
        if pattern.is_empty() {
            return false;
        }
        if pattern == "*" {
            return true;
        }
        if let Some(suffix) = pattern.strip_prefix("*.") {
            host.len() > suffix.len() + 1
                && host.ends_with(suffix)
                && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
        } else {
            host == pattern
        }
    })
}

/// Reject whitelist entries that would silently match nothing.
///
/// `*` is accepted *because* decryption is gated on the client's ALPN: a tunnel that did not
/// offer HTTP/1.1 is relayed byte-for-byte, so a catch-all whitelist cannot cut off MQTT or a
/// private binary protocol — it only declines to read them. Before that gate existed this
/// pattern had to be refused.
///
/// Middle-of-name wildcards (`api.*.com`) are still refused: [`decrypt_for`] would never
/// match them, and a silent no-op looks like a tool bug.
pub fn validate_patterns(patterns: &[String]) -> Result<(), String> {
    for raw in patterns {
        let pattern = raw.trim();
        if pattern.is_empty() {
            continue;
        }
        if pattern == "*" {
            continue;
        }
        match pattern.strip_prefix("*.") {
            Some(suffix) if !suffix.is_empty() && !suffix.contains('*') => continue,
            Some(_) => return Err(format!("通配只支持 * 或 *.example.com 形式：{pattern}")),
            None if pattern.contains('*') => {
                return Err(format!("通配只支持 * 或 *.example.com 形式：{pattern}"))
            }
            None => continue,
        }
    }
    Ok(())
}

/// Write a copy of the CA certificate where the user can pick it up (device install).
pub fn export_ca(ca: &CertAuthority, dest: &Path) -> Result<(), String> {
    fs::write(dest, ca.ca_pem()).map_err(|e| format!("导出 CA 证书到 {} 失败: {e}", dest.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway directory per test: no dev-dependency just to get one.
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "loglens-tls-{}-{}-{seq}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn ca() -> (TempDir, Arc<CertAuthority>) {
        let dir = TempDir::new();
        let ca = CertAuthority::load_or_create(dir.path()).unwrap();
        (dir, Arc::new(ca))
    }

    #[test]
    fn whitelist_validation_rejects_silent_no_ops() {
        assert!(validate_patterns(&[]).is_ok(), "留空是合法的：只记元数据");
        assert!(
            validate_patterns(&["api.example.com".to_string(), " *.corp.cn ".to_string()]).is_ok()
        );
        assert!(
            validate_patterns(&["*".to_string()]).is_ok(),
            "* 是合法的全解密：解密前会看 ALPN，非 HTTP 隧道只透传"
        );
        assert!(
            validate_patterns(&["*.".to_string()]).is_err(),
            "空后缀没有意义"
        );
        assert!(
            validate_patterns(&["api.*.com".to_string()]).is_err(),
            "中间通配永远匹配不到，必须报错而不是静默无效"
        );
    }

    fn catch_all_pattern_selects_everything() {
        let list = vec!["*".to_string()];
        for host in ["api.example.com", "10.1.2.3", "a", "localhost"] {
            assert!(decrypt_for(host, &list), "* 应覆盖 {host}");
        }
        assert!(!decrypt_for("", &list));
        // 通配列表里混了空项也不该误伤：空项被忽略，* 仍然生效。
        assert!(decrypt_for("a.b", &["  ".to_string(), "*".to_string()]));
    }

    #[test]
    fn exact_and_wildcard_patterns_do_not_overreach() {
        let list = vec!["api.example.com".to_string(), "*.corp.cn".to_string()];
        assert!(decrypt_for("api.example.com", &list));
        assert!(decrypt_for("API.Example.COM", &list));
        assert!(decrypt_for("a.corp.cn", &list));
        assert!(decrypt_for("a.b.corp.cn", &list));
        assert!(!decrypt_for("corp.cn", &list), "通配不吃裸域名");
        assert!(!decrypt_for("xcorp.cn", &list), "后缀必须落在点后");
        assert!(!decrypt_for("api.example.com.evil.cn", &list));
        assert!(!decrypt_for("", &list));
        assert!(!decrypt_for("api.example.com", &[]));
    }

    #[test]
    fn ca_is_created_once_and_reloaded_from_disk() {
        let dir = TempDir::new();
        let first = CertAuthority::load_or_create(dir.path()).unwrap();
        let again = CertAuthority::load_or_create(dir.path()).unwrap();
        assert_eq!(first.ca_pem(), again.ca_pem(), "重启后必须复用同一张 CA");
        assert!(dir.path().join(CA_CERT).exists());
        assert!(dir.path().join(CA_KEY).exists());
    }

    #[test]
    fn a_missing_key_regenerates_the_whole_authority() {
        let dir = TempDir::new();
        let first = CertAuthority::load_or_create(dir.path()).unwrap();
        fs::remove_file(dir.path().join(CA_KEY)).unwrap();
        let second = CertAuthority::load_or_create(dir.path()).unwrap();
        assert_ne!(first.ca_pem(), second.ca_pem());
    }

    #[test]
    fn leaf_certificates_cover_the_host_and_are_cached() {
        let (_dir, ca) = ca();
        let leaf = ca.leaf_for("api.example.com").unwrap();
        let same = ca.leaf_for("API.example.com").unwrap();
        assert!(Arc::ptr_eq(&leaf, &same), "同主机必须命中缓存");
        assert_eq!(leaf.cert.len(), 2, "叶子 + CA 组成完整链");
        let other = ca.leaf_for("other.example.com").unwrap();
        assert_ne!(leaf.cert[0], other.cert[0]);
    }

    #[test]
    fn an_exported_ca_matches_what_the_authority_holds() {
        let (dir, ca) = ca();
        let dest = dir.path().join("export.pem");
        export_ca(&ca, &dest).unwrap();
        assert_eq!(fs::read_to_string(&dest).unwrap(), ca.ca_pem());
    }
}
