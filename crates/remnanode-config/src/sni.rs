//! Derived node-API SNI (upstream `decode-servername.util.ts`, node >= 3.x).
//!
//! The panel connects to the node API using a hostname derived from the
//! SECRET_KEY instead of a real domain. The mux must recognise it to route
//! the connection to the API server rather than to xray.

use hkdf::Hkdf;
use sha2::Sha256;

const HKDF_INFO: &[u8] = b"rw-v1";
const TLDS: [&str; 6] = ["com", "net", "org", "io", "dev", "app"];

/// Strip PEM armor lines and keep only base64 characters.
fn canon(pem: &str) -> String {
    let mut out = String::with_capacity(pem.len());
    let mut rest = pem;
    // Drop every `-----...-----` marker (BEGIN/END lines).
    while let Some(start) = rest.find("-----") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 5..];
        match after.find("-----") {
            Some(end) if !after[..end].contains('-') => rest = &after[end + 5..],
            _ => {
                out.push_str("-----");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out.retain(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=');
    out
}

pub fn derive_sni(ca_cert_pem: &str, jwt_public_key: &str) -> String {
    let mut ikm = canon(jwt_public_key).into_bytes();
    ikm.extend_from_slice(canon(ca_cert_pem).as_bytes());

    let hk = Hkdf::<Sha256>::new(Some(&[]), &ikm);
    let mut okm = [0u8; 22];
    hk.expand(HKDF_INFO, &mut okm).expect("22 bytes is a valid HKDF-SHA256 length");

    format!(
        "{}.{}.{}",
        hex::encode(&okm[..16]),
        hex::encode(&okm[16..21]),
        TLDS[okm[21] as usize % TLDS.len()]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected value computed with upstream's Node.js `deriveSni`.
    #[test]
    fn matches_upstream() {
        let ca = "-----BEGIN CERTIFICATE-----\nMIIBszCCAVmgAwIBAgIU\nabc+/=\n-----END CERTIFICATE-----";
        let jwt = "-----BEGIN PUBLIC KEY-----\r\nMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE\r\n-----END PUBLIC KEY-----\r\n";
        assert_eq!(derive_sni(ca, jwt), "887cf8400d217739ea0916a2fc82ed49.2e336457d7.net");
    }
}
