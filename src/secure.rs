//! Encrypted links between devices, using the Noise XX handshake: both sides prove they
//! hold the private key behind their id, and every link gets fresh keys.

use crate::id::{DeviceId, random};
use anyhow::{Context, Result, bail, ensure};
use blake2::{Blake2s256, Digest};
use serde::{Serialize, de::DeserializeOwned};
use snow::{Builder, HandshakeState, StatelessTransportState};
use std::{
    io::{BufReader, Read, Write},
    net::{Shutdown, TcpStream},
    sync::Arc,
    time::Duration,
};

const PATTERN: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"unborder/1";
const TAG: usize = 16;
const MAX_FRAME: usize = u16::MAX as usize;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct Identity {
    private: [u8; 32],
    pub id: DeviceId,
}

impl Identity {
    pub fn generate() -> Self {
        let pair = builder()
            .generate_keypair()
            .expect("randomness is available");
        Self {
            private: pair.private.try_into().expect("keys are 32 bytes"),
            id: DeviceId::from_slice(&pair.public).expect("keys are 32 bytes"),
        }
    }

    /// Private key followed by public key.
    pub fn to_bytes(&self) -> [u8; 64] {
        let mut bytes = [0; 64];
        bytes[..32].copy_from_slice(&self.private);
        bytes[32..].copy_from_slice(&self.id.0);
        bytes
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        (bytes.len() == 64).then(|| Self {
            private: bytes[..32].try_into().expect("length checked"),
            id: DeviceId::from_slice(&bytes[32..]).expect("length checked"),
        })
    }
}

/// One encrypted connection whose other end has proven it is `peer`.
pub struct Link {
    pub tx: Sender,
    pub rx: Receiver,
    pub peer: DeviceId,
    /// Unique to this connection; both ends see the same value only if nobody is in between.
    pub fingerprint: [u8; 32],
}

pub struct Sender {
    stream: TcpStream,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    plain: Vec<u8>,
    frame: Vec<u8>,
}

pub struct Receiver {
    stream: BufReader<TcpStream>,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    frame: Vec<u8>,
    plain: Vec<u8>,
}

impl Link {
    pub fn connect(stream: TcpStream, me: &Identity) -> Result<Self> {
        Self::handshake(stream, me, true)
    }

    pub fn accept(stream: TcpStream, me: &Identity) -> Result<Self> {
        Self::handshake(stream, me, false)
    }

    fn handshake(mut stream: TcpStream, me: &Identity, initiator: bool) -> Result<Self> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;

        let builder = builder()
            .local_private_key(&me.private)?
            .prologue(PROLOGUE)?;
        let mut noise: HandshakeState = if initiator {
            builder.build_initiator()?
        } else {
            builder.build_responder()?
        };

        let mut buf = [0; 256];
        while !noise.is_handshake_finished() {
            if noise.is_my_turn() {
                let n = noise.write_message(&[], &mut buf)?;
                let mut frame = (n as u16).to_le_bytes().to_vec();
                frame.extend_from_slice(&buf[..n]);
                stream.write_all(&frame)?;
            } else {
                let mut len = [0; 2];
                stream.read_exact(&mut len)?;
                let len = u16::from_le_bytes(len) as usize;
                let mut frame = [0; 256];
                ensure!(len <= frame.len(), "oversized handshake");
                stream.read_exact(&mut frame[..len])?;
                noise.read_message(&frame[..len], &mut buf)?;
            }
        }

        let peer = noise
            .get_remote_static()
            .and_then(DeviceId::from_slice)
            .context("no peer key")?;
        ensure!(peer != me.id, "connected to ourselves");
        let fingerprint = noise.get_handshake_hash().try_into()?;
        let noise = Arc::new(noise.into_stateless_transport_mode()?);
        Ok(Self {
            tx: Sender {
                stream: stream.try_clone()?,
                noise: noise.clone(),
                nonce: 0,
                plain: Vec::new(),
                frame: Vec::new(),
            },
            rx: Receiver {
                stream: BufReader::with_capacity(MAX_FRAME + 2, stream),
                noise,
                nonce: 0,
                frame: Vec::new(),
                plain: vec![0; MAX_FRAME],
            },
            peer,
            fingerprint,
        })
    }

    pub fn stream(&self) -> &TcpStream {
        &self.tx.stream
    }
}

impl Sender {
    pub fn send<T: Serialize>(&mut self, message: &T) -> Result<()> {
        self.plain.clear();
        postcard::to_io(message, &mut self.plain)?;
        let len = self.plain.len() + TAG;
        ensure!(len <= MAX_FRAME, "message too large");

        // One buffer, one write: the length and the message leave in the same packet.
        self.frame.resize(2 + len, 0);
        self.frame[..2].copy_from_slice(&(len as u16).to_le_bytes());
        self.noise
            .write_message(self.nonce, &self.plain, &mut self.frame[2..])?;
        self.nonce += 1;
        self.stream.write_all(&self.frame)?;
        Ok(())
    }

    /// Lets the other end read everything sent so far, and then nothing more.
    pub fn close(&self) {
        let _ = self.stream.shutdown(Shutdown::Write);
    }
}

impl Receiver {
    pub fn recv<T: DeserializeOwned>(&mut self) -> Result<T> {
        let mut len = [0; 2];
        self.stream.read_exact(&mut len)?;
        let len = u16::from_le_bytes(len) as usize;
        if len < TAG {
            bail!("truncated frame");
        }
        self.frame.resize(len, 0);
        self.stream.read_exact(&mut self.frame)?;
        // The nonce is a counter, so replayed, dropped or reordered frames fail to decrypt.
        let n = self
            .noise
            .read_message(self.nonce, &self.frame, &mut self.plain)?;
        self.nonce += 1;
        Ok(postcard::from_bytes(&self.plain[..n])?)
    }

    pub fn set_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        Ok(self.stream.get_ref().set_read_timeout(timeout)?)
    }
}

fn builder<'a>() -> Builder<'a> {
    Builder::new(PATTERN.parse().expect("the pattern is valid"))
}

pub fn new_nonce() -> [u8; 32] {
    random()
}

/// The initiator commits to its nonce before seeing the other one. Without this, someone in
/// the middle could try nonces until both screens happened to show the same six digits.
pub fn commitment(nonce: &[u8; 32]) -> [u8; 32] {
    hash(&[b"unborder commit", nonce])
}

/// The six digits both people compare. They match only if both devices are on the same
/// connection; an attacker in the middle has a one in a million chance per attempt.
pub fn pairing_code(fingerprint: &[u8; 32], initiator: &[u8; 32], responder: &[u8; 32]) -> String {
    let digest = hash(&[b"unborder code", fingerprint, initiator, responder]);
    let number = u64::from_le_bytes(digest[..8].try_into().expect("digest is 32 bytes"));
    format!("{:06}", number % 1_000_000)
}

fn hash(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Blake2s256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    fn pair() -> (Link, Link, Identity, Identity) {
        let (a, b) = (Identity::generate(), Identity::generate());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = b.clone();
        let t = thread::spawn(move || Link::accept(listener.accept().unwrap().0, &server).unwrap());
        let client = Link::connect(TcpStream::connect(addr).unwrap(), &a).unwrap();
        (client, t.join().unwrap(), a, b)
    }

    #[test]
    fn both_ends_learn_who_they_talk_to() {
        let (mut client, mut server, a, b) = pair();
        assert_eq!(client.peer, b.id);
        assert_eq!(server.peer, a.id);
        assert_eq!(client.fingerprint, server.fingerprint);
        for i in 0..100u32 {
            client.tx.send(&i).unwrap();
            assert_eq!(server.rx.recv::<u32>().unwrap(), i);
        }
        server.tx.send(&"hello".to_owned()).unwrap();
        assert_eq!(client.rx.recv::<String>().unwrap(), "hello");
    }

    #[test]
    fn tampering_and_replay_are_detected() {
        let (mut client, mut server, ..) = pair();
        client.tx.send(&1u32).unwrap();
        server.rx.recv::<u32>().unwrap();
        // Send the same encrypted frame again.
        let frame = client.tx.frame.clone();
        client.tx.stream.write_all(&frame).unwrap();
        assert!(server.rx.recv::<u32>().is_err());
    }

    #[test]
    fn plaintext_never_appears_on_the_wire() {
        let (mut client, ..) = pair();
        client
            .tx
            .send(&"correct horse battery staple".to_owned())
            .unwrap();
        assert!(!client.tx.frame.windows(7).any(|w| w == b"battery"));
    }

    #[test]
    fn a_relay_in_the_middle_shows_different_codes() {
        // The attacker completes a separate handshake with each victim.
        let (victim_a, attacker_a, ..) = pair();
        let (attacker_b, victim_b, ..) = pair();
        let (na, nb) = (new_nonce(), new_nonce());
        let shown_a = pairing_code(&victim_a.fingerprint, &na, &nb);
        let shown_b = pairing_code(&victim_b.fingerprint, &na, &nb);
        assert_ne!(shown_a, shown_b);
        drop((attacker_a, attacker_b));
        assert_eq!(shown_a.len(), 6);
    }

    #[test]
    fn identity_round_trips() {
        let id = Identity::generate();
        let copy = Identity::from_bytes(&id.to_bytes()).unwrap();
        assert_eq!(copy.id, id.id);
        assert!(Identity::from_bytes(&[0; 10]).is_none());
    }
}
