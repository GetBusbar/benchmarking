// SPDX-License-Identifier: Apache-2.0
// Copyright (C) 2026 Busbar Inc and contributors
//
// HTTPS ON THE MOCK, KEPT LIGHT (engine v1.2). Some gateways pin a real cloud endpoint over HTTPS
// (Bedrock runtime hosts, googleapis.com, the AWS SDK's default endpoints). With the box's DNS
// answering every name with the mock's address (dns.rs), those connections arrive here, on :443.
//
// - A certificate authority generated at start-up, for this run only. Its certificate is served at
//   `GET /__mock/ca` on the plain listener; the engine adds it to the gateway's trust bundle. The
//   private keys never leave this process.
// - One ECDSA P-256 key for every leaf. A leaf certificate is issued from the run's authority the
//   first time a name (SNI) is seen and cached, so a name costs one signature per run.
// - TLS 1.3 only, rustls with the ring provider. Stateless session tickets so a reconnecting client
//   resumes instead of paying a full handshake, and keep-alive as on the plain listener, so a pooled
//   gateway pays the handshake about once per connection it keeps.
// - Routing and handlers are the plain listener's, unchanged: the same `handle`.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PublicKeyData, PKCS_ECDSA_P256_SHA256,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::{CertifiedKey, SigningKey};

/// The name a client that sends no SNI (it connected to a bare IP) is issued a certificate for.
const NO_SNI_NAME: &str = "localhost";

/// The run's certificate authority and the leaf certificates it has issued so far.
pub struct RunCa {
    issuer: Issuer<'static, KeyPair>,
    ca_der: CertificateDer<'static>,
    ca_pem: String,
    leaf_key: KeyPair,
    leaf_signer: Arc<dyn SigningKey>,
    issued: RwLock<HashMap<String, Arc<CertifiedKey>>>,
}

impl std::fmt::Debug for RunCa {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunCa").finish_non_exhaustive()
    }
}

impl RunCa {
    /// A fresh authority and leaf key, generated now.
    pub fn generate() -> Result<Self, String> {
        let ca_key =
            KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| format!("ca key: {e}"))?;
        let mut params = CertificateParams::default();
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, "On the Bench mock run CA");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        params.not_before = rcgen::date_time_ymd(2025, 1, 1);
        params.not_after = rcgen::date_time_ymd(2035, 1, 1);
        let ca_cert = params
            .self_signed(&ca_key)
            .map_err(|e| format!("ca certificate: {e}"))?;
        let leaf_key =
            KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| format!("leaf key: {e}"))?;
        let leaf_signer = rustls::crypto::ring::sign::any_ecdsa_type(&PrivateKeyDer::Pkcs8(
            PrivatePkcs8KeyDer::from(leaf_key.serialize_der()),
        ))
        .map_err(|e| format!("leaf signer: {e}"))?;
        Ok(RunCa {
            ca_der: ca_cert.der().clone(),
            ca_pem: ca_cert.pem(),
            issuer: Issuer::new(params, ca_key),
            leaf_key,
            leaf_signer,
            issued: RwLock::new(HashMap::new()),
        })
    }

    /// The authority's certificate, PEM. What a gateway must trust.
    pub fn ca_pem(&self) -> &str {
        &self.ca_pem
    }

    /// SHA-256 digest of the shared leaf key's DER SubjectPublicKeyInfo.
    /// Every leaf certificate issued by this RunCa shares `leaf_key`, so pinning this SPKI
    /// matches every TLS hostname served by the mock without manual key extraction.
    pub fn leaf_spki_sha256(&self) -> [u8; 32] {
        let spki_der = self.leaf_key.subject_public_key_info();
        sha256_bytes(&spki_der)
    }

    /// JSON payload served at `GET /__mock/spki` (base64 + hex + `sha256/...` pin string).
    pub fn spki_json(&self) -> String {
        let digest = self.leaf_spki_sha256();
        let b64 = base64_encode(&digest);
        let hex = hex_lower(&digest);
        format!(
            r#"{{"spki_sha256_base64":"{b64}","spki_sha256_hex":"{hex}","pin":"sha256/{b64}"}}"#
        )
    }

    /// The certificate for `name`, issued on first sight and cached for the run.
    fn certified_for(&self, name: &str) -> Option<Arc<CertifiedKey>> {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        if let Some(ck) = self.issued.read().ok()?.get(&name) {
            return Some(ck.clone());
        }
        let mut params = CertificateParams::new(vec![name.clone()]).ok()?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, name.as_str());
        params.is_ca = IsCa::NoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.use_authority_key_identifier_extension = true;
        params.not_before = rcgen::date_time_ymd(2025, 1, 1);
        params.not_after = rcgen::date_time_ymd(2035, 1, 1);
        let leaf = match params.signed_by(&self.leaf_key, &self.issuer) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("mock tls: could not issue a certificate for {name:?}: {e}");
                return None;
            }
        };
        let ck = Arc::new(CertifiedKey::new(
            vec![leaf.der().clone(), self.ca_der.clone()],
            self.leaf_signer.clone(),
        ));
        let mut issued = self.issued.write().ok()?;
        // A concurrent first sight of the same name may have won the race; keep whichever landed.
        Some(issued.entry(name).or_insert(ck).clone())
    }
}

impl ResolvesServerCert for RunCa {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.certified_for(hello.server_name().unwrap_or(NO_SNI_NAME))
    }
}

/// The listener's TLS configuration: TLS 1.3 only, ring, per-SNI leaves from `ca`, tickets on.
pub fn server_config(ca: Arc<RunCa>) -> Result<rustls::ServerConfig, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("tls versions: {e}"))?
        .with_no_client_auth()
        .with_cert_resolver(ca);
    // Both, because hyper's auto builder serves either; a client that asks for h2 gets it, as it
    // would from the real provider.
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    cfg.ticketer =
        rustls::crypto::ring::Ticketer::new().map_err(|e| format!("tls ticketer: {e}"))?;
    Ok(cfg)
}

/// Pure-Rust FIPS 180-4 SHA-256 (zero external crate dependencies, keeping Cargo.lock locked).
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn hex_lower(input: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(input.len() * 2);
    for &b in input {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_test_vectors() {
        assert_eq!(
            hex_lower(&sha256_bytes(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_lower(&sha256_bytes(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn run_ca_emits_valid_spki_json() {
        let ca = RunCa::generate().unwrap();
        let json: serde_json::Value = serde_json::from_str(&ca.spki_json()).unwrap();
        let hex = json["spki_sha256_hex"].as_str().unwrap();
        let b64 = json["spki_sha256_base64"].as_str().unwrap();
        let pin = json["pin"].as_str().unwrap();
        assert_eq!(hex.len(), 64);
        assert_eq!(b64.len(), 44);
        assert_eq!(pin, format!("sha256/{b64}"));
    }
}
