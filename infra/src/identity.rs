//! Node identity: one Ed25519 key (signatures, address) and one X25519 key (encryption), both from a 32-byte seed.
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand_core::{OsRng, RngCore};
use std::{io, path::Path};
use x25519_dalek::{PublicKey as XPublic, StaticSecret};

/// A Skein address: 16 bytes, always starting with 5c1e, derived from the public key (like an IPv6 address).
pub type Addr = [u8; 16];

pub fn addr_of(vk: &[u8; 32]) -> Addr {
    let h = blake3::hash(vk);
    let mut a = [0u8; 16];
    a[..2].copy_from_slice(&[0x5c, 0x1e]);
    a[2..].copy_from_slice(&h.as_bytes()[..14]);
    a
}

/// `5c1e:xxxx:xxxx:xxxx:xxxx:xxxx:xxxx:xxxx`
pub fn fmt_addr(a: &Addr) -> String {
    a.chunks(2).map(|c| format!("{:02x}{:02x}", c[0], c[1])).collect::<Vec<_>>().join(":")
}

pub fn parse_addr(s: &str) -> Option<Addr> {
    let groups: Vec<&str> = s.split(':').collect();
    if groups.len() != 8 || groups.iter().any(|g| g.len() != 4) {
        return None;
    }
    let mut a = [0u8; 16];
    for (i, g) in groups.iter().enumerate() {
        let v = u16::from_str_radix(g, 16).ok()?;
        a[i * 2..i * 2 + 2].copy_from_slice(&v.to_be_bytes());
    }
    (a[0] == 0x5c && a[1] == 0x1e).then_some(a)
}

/// The address as 32 hex digits without colons, usable as a host name: `5c1e0123….skein.localhost`.
pub fn hex_addr(a: &Addr) -> String {
    a.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_hex_addr(s: &str) -> Option<Addr> {
    if s.len() != 32 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut a = [0u8; 16];
    for (i, b) in a.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    (a[0] == 0x5c && a[1] == 0x1e).then_some(a)
}

pub fn verify(vk: &[u8; 32], msg: &[u8], sig: &[u8]) -> bool {
    let (Ok(vk), Ok(sig)) = (VerifyingKey::from_bytes(vk), Signature::from_slice(sig)) else { return false };
    vk.verify(msg, &sig).is_ok()
}

pub struct Identity {
    sk: SigningKey,
    xs: StaticSecret,
}

impl Identity {
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let xs = StaticSecret::from(blake3::derive_key("skein x25519 v1", &seed));
        Identity { sk: SigningKey::from_bytes(&seed), xs }
    }
    pub fn generate() -> Self {
        let mut seed = [0u8; 32];
        OsRng.fill_bytes(&mut seed);
        Self::from_seed(seed)
    }
    /// Load the seed from `path`, or create it if the file does not exist. The file is the node's private key: keep it
    /// secret. A file that exists but is not a key is an error, never overwritten (that would lose the node's identity
    /// and its names). A new key file is readable by its owner only (on Unix).
    pub fn load_or_create(path: &Path) -> io::Result<Self> {
        match std::fs::read(path) {
            Ok(b) => match <[u8; 32]>::try_from(b.as_slice()) {
                Ok(seed) => Ok(Self::from_seed(seed)),
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} is not a Skein key (32 bytes expected, {} found); it was left untouched", path.display(), b.len()),
                )),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let id = Self::generate();
                let mut o = std::fs::OpenOptions::new();
                o.write(true).create_new(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
                io::Write::write_all(&mut o.open(path)?, &id.sk.to_bytes())?;
                Ok(id)
            }
            Err(e) => Err(e),
        }
    }
    pub fn vk(&self) -> [u8; 32] {
        self.sk.verifying_key().to_bytes()
    }
    pub fn xpub(&self) -> [u8; 32] {
        XPublic::from(&self.xs).to_bytes()
    }
    pub fn addr(&self) -> Addr {
        addr_of(&self.vk())
    }
    pub fn sign(&self, msg: &[u8]) -> Vec<u8> {
        self.sk.sign(msg).to_bytes().to_vec()
    }
    pub fn xsecret(&self) -> &StaticSecret {
        &self.xs
    }
}
