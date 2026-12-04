use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

use base64::engine::{general_purpose, GeneralPurpose};
use base64::Engine;
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
use rustls::pki_types::pem::{PemObject, SectionKind};

use crate::{create_temp, dir_of, io_at, Error};

/// A raw Ed25519 public key.
pub type PublicKey = [u8; 32];

/// PKCS#8 v1 for Ed25519 up to the seed: the v0 key file's DER, so a key
/// we create is byte-for-byte one any v0 implementation could have.
const PKCS8_PREFIX: [u8; 16] =
    [0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20];

/// One DER element: tag, then the value, with the rest of input. Lengths
/// must be minimal, as ring required.
fn tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = match first {
        n if n < 0x80 => (n as usize, rest),
        0x81 => {
            let (&n, rest) = rest.split_first()?;
            (n >= 0x80).then_some((n as usize, rest))?
        }
        0x82 => {
            let (n, rest) = rest.split_first_chunk::<2>()?;
            let n = u16::from_be_bytes(*n) as usize;
            (n >= 0x100).then_some((n, rest))?
        }
        _ => return None,
    };
    let (value, rest) = rest.split_at_checked(len)?;
    Some((tag, value, rest))
}

/// The seed and, for v2, the public key of an Ed25519 PKCS#8 key, read as
/// ring read it (pkcs8::unwrap_key__): optional attributes skipped, the
/// public key under [1] either as RFC 5958 has it or as the explicit [1]
/// older ring wrote, and nothing after the key. aws-lc-rs refuses some of
/// these, and a key that loaded before must keep loading: it's on disk, or
/// in an app's keychain.
fn ed25519_pkcs8(der: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    const ALG: [u8; 5] = [0x06, 0x03, 0x2b, 0x65, 0x70];
    let (0x30, body, []) = tlv(der)? else { return None };
    let (0x02, version, body) = tlv(body)? else { return None };
    let v2 = match version {
        [0] => false,
        [1] => true,
        _ => return None,
    };
    let (0x30, alg, body) = tlv(body)? else { return None };
    if alg != ALG {
        return None;
    }
    let (0x04, private, mut body) = tlv(body)? else { return None };
    let (0x04, seed, []) = tlv(private)? else { return None };
    if seed.len() != 32 {
        return None;
    }
    if let Some((0xa0, _, rest)) = tlv(body) {
        body = rest;
    }
    if !v2 {
        return body.is_empty().then_some((seed, None));
    }
    let bits = match tlv(body)? {
        (0x81, bits, []) => bits,
        (0xa1, inner, []) => match tlv(inner)? {
            (0x03, bits, []) => bits,
            _ => return None,
        },
        _ => return None,
    };
    let [0, public @ ..] = bits else { return None };
    Some((seed, Some(public)))
}

/// This process's long-term key.
pub struct Identity {
    pkcs8: Vec<u8>,
    public: PublicKey,
}

impl Identity {
    /// Reads a PEM PKCS#8 Ed25519 key from path, creating one (file 0600,
    /// directory 0700) if the file doesn't exist.
    pub fn load_or_create(path: &Path) -> Result<Identity, Error> {
        let b = match fs::read(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return create(path),
            Err(e) => return Err(io_at("read", path, e)),
            Ok(b) => b,
        };
        // Like ssh with an unprotected private key: refuse rather than use a
        // key others may have read.
        if let Ok(md) = fs::metadata(path) {
            let perm = md.permissions().mode() & 0o777;
            if perm & 0o077 != 0 {
                return Err(Error::Msg(format!(
                    "auth: {} is accessible by others (mode {perm:04o}); chmod 600 it",
                    path.display()
                )));
            }
        }
        // pem.Decode looks at the first block only.
        let der = match <(SectionKind, Vec<u8>)>::from_pem_slice(&b) {
            Ok((SectionKind::PrivateKey, der)) => der,
            _ => return Err(Error::Msg(format!("auth: {}: not a PEM private key", path.display()))),
        };
        Identity::from_pkcs8(der).map_err(|e| Error::Msg(format!("auth: {}: {e}", path.display())))
    }

    /// An identity from a PKCS#8 (v1 or v2) Ed25519 private key.
    pub fn from_pkcs8(der: Vec<u8>) -> Result<Identity, Error> {
        let (seed, public) =
            ed25519_pkcs8(&der).ok_or_else(|| Error::Msg("not an Ed25519 PKCS#8 key".into()))?;
        let kp = match public {
            Some(p) => Ed25519KeyPair::from_seed_and_public_key(seed, p),
            None => Ed25519KeyPair::from_seed_unchecked(seed),
        }
        .map_err(|e| Error::Msg(format!("not an Ed25519 PKCS#8 key ({e})")))?;
        // TLS parses the key again (rcgen, rustls) with aws-lc-rs, which
        // refuses some layouts ring took: hand it the v1 form.
        let der = [&PKCS8_PREFIX[..], seed].concat();
        let public = kp.public_key().as_ref().try_into().expect("Ed25519 public key is 32 bytes");
        Ok(Identity { pkcs8: der, public })
    }

    /// A fresh random identity, not saved anywhere.
    pub fn generate() -> Identity {
        let mut seed = [0u8; 32];
        aws_lc_rs::rand::SecureRandom::fill(&aws_lc_rs::rand::SystemRandom::new(), &mut seed).expect("system random");
        let mut der = PKCS8_PREFIX.to_vec();
        der.extend_from_slice(&seed);
        Identity::from_pkcs8(der).expect("generated key parses")
    }

    /// The identity's public key.
    pub fn public(&self) -> PublicKey {
        self.public
    }

    /// The private key as PKCS#8 DER.
    pub fn pkcs8(&self) -> &[u8] {
        &self.pkcs8
    }
}

fn create(path: &Path) -> Result<Identity, Error> {
    let id = Identity::generate();
    let dir = dir_of(path);
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| io_at("mkdir", dir, e))?;
    // Write the whole key under a temporary name, then link it into place:
    // the link fails if another process got there first, and nobody ever
    // sees a half-written key. The loser reads the winner's.
    let (mut f, tmp) = create_temp(dir, ".key-")?;
    f.write_all(pem_encode("PRIVATE KEY", &id.pkcs8).as_bytes()).map_err(|e| io_at("write", &tmp.0, e))?;
    drop(f);
    match fs::hard_link(&tmp.0, path) {
        Ok(()) => Ok(id),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Identity::load_or_create(path),
        Err(e) => Err(io_at("link", path, e)),
    }
}

/// pem.Encode's output: 64-column base64 between the armor lines.
fn pem_encode(kind: &str, der: &[u8]) -> String {
    let b = general_purpose::STANDARD.encode(der);
    let mut s = format!("-----BEGIN {kind}-----\n");
    for line in b.as_bytes().chunks(64) {
        s.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
        s.push('\n');
    }
    s.push_str(&format!("-----END {kind}-----\n"));
    s
}

/// Standard base64, padded, but lenient about trailing bits and ignoring
/// line breaks, so keys other v0 implementations wrote still load.
const STD: GeneralPurpose =
    GeneralPurpose::new(&base64::alphabet::STANDARD, general_purpose::PAD.with_decode_allow_trailing_bits(true));

/// Encodes a public key as base64 of its raw 32 bytes.
pub fn encode_key(k: &PublicKey) -> String {
    STD.encode(k)
}

/// Parses encode_key's output.
pub fn decode_key(s: &str) -> Result<PublicKey, Error> {
    let s: String = s.chars().filter(|&c| c != '\r' && c != '\n').collect();
    let b = STD.decode(s).map_err(|e| Error::Msg(format!("auth: bad key: {e}")))?;
    b.as_slice().try_into().map_err(|_| Error::Msg(format!("auth: bad key: {} bytes", b.len())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;

    #[test]
    fn identity_persists() {
        let t = TempDir::new();
        let dir = t.path().join("cfg");
        let path = dir.join("server.key");
        let a = Identity::load_or_create(&path).unwrap();
        let b = Identity::load_or_create(&path).unwrap();
        assert_eq!(a.public(), b.public(), "identity changed on reload");
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&dir), 0o700);
        // The file is exactly the v0 layout: PKCS#8 in PEM, 64-column lines.
        assert_eq!(fs::read_to_string(&path).unwrap(), pem_encode("PRIVATE KEY", a.pkcs8()));
        assert_eq!(a.pkcs8().len(), 48);
    }

    #[test]
    fn identity_bad_file() {
        let t = TempDir::new();
        let path = t.path().join("bad.key");
        write_mode(&path, b"nope", 0o600);
        assert!(Identity::load_or_create(&path).is_err(), "garbage key loaded");
        write_mode(&path, b"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n", 0o600);
        assert!(Identity::load_or_create(&path).is_err(), "bad PKCS#8 loaded");
        assert!(Identity::load_or_create(t.path()).is_err(), "directory loaded as key");
    }

    /// A PKCS#8 Ed25519 key for seed: version, then what follows the seed.
    fn pkcs8(version: u8, seed: &[u8], after: &[u8]) -> Vec<u8> {
        let n = seed.len() as u8;
        let mut body = vec![0x02, 0x01, version, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, n + 2, 0x04, n];
        body.extend_from_slice(seed);
        body.extend_from_slice(after);
        [&[0x30, body.len() as u8][..], &body].concat()
    }

    // Every layout ring loaded still loads, as the same key; what it
    // refused, including trailing bytes, is still refused.
    #[test]
    fn pkcs8_layouts_ring_took() {
        let id = Identity::generate();
        let seed = &id.pkcs8()[PKCS8_PREFIX.len()..];
        let rfc = [&[0x81, 0x21, 0x00][..], &id.public()].concat();
        let legacy = [&[0xa1, 0x23, 0x03, 0x21, 0x00][..], &id.public()].concat();
        let attrs = [0xa0, 0x00];
        for (name, der) in [
            ("v1", pkcs8(0, seed, &[])),
            ("v1 attributes", pkcs8(0, seed, &attrs)),
            ("v2", pkcs8(1, seed, &rfc)),
            ("v2 legacy [1]", pkcs8(1, seed, &legacy)),
            ("v2 attributes", pkcs8(1, seed, &[&attrs[..], &rfc].concat())),
            ("v2 legacy [1] attributes", pkcs8(1, seed, &[&attrs[..], &legacy].concat())),
        ] {
            let got = Identity::from_pkcs8(der).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(got.public(), id.public(), "{name}");
            assert_eq!(got.pkcs8(), id.pkcs8(), "{name}: not handed on as v1");
        }
        let other = [&[0x81, 0x21, 0x00][..], &Identity::generate().public()].concat();
        for (name, der) in [
            ("trailing byte", [id.pkcs8(), &[0]].concat()),
            ("two keys", [id.pkcs8(), id.pkcs8()].concat()),
            ("v2 trailing byte", [&pkcs8(1, seed, &rfc)[..], &[0]].concat()),
            ("v2 without public key", pkcs8(1, seed, &[])),
            ("v1 with public key", pkcs8(0, seed, &rfc)),
            ("v2 public key not the seed's", pkcs8(1, seed, &other)),
            ("version 2", pkcs8(2, seed, &rfc)),
            ("short seed", pkcs8(0, &seed[..31], &[])),
        ] {
            assert!(Identity::from_pkcs8(der).is_err(), "{name} accepted");
        }
    }

    #[test]
    fn key_round_trip() {
        let id = Identity::generate();
        let s = encode_key(&id.public());
        assert_eq!(decode_key(&s).unwrap(), id.public());
        assert!(decode_key("!!").is_err(), "bad base64 accepted");
        assert!(decode_key("AAAA").is_err(), "short key accepted");
    }

    #[test]
    fn identity_refuses_unprotected_key() {
        let t = TempDir::new();
        let path = t.path().join("id.key");
        Identity::load_or_create(&path).unwrap();
        chmod(&path, 0o644);
        let err = Identity::load_or_create(&path).err().expect("0644 key loaded");
        assert!(err.to_string().contains("chmod 600"), "{err}");
        chmod(&path, 0o600);
        Identity::load_or_create(&path).unwrap();
    }
}
