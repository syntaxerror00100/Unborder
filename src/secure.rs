//! Encrypted links between devices, using the Noise XX handshake: both sides prove they
//! hold the private key behind their id, and every link gets fresh keys.

use crate::id::{DeviceId, random};
use anyhow::{Context, Result, bail, ensure};
use blake2::{Blake2s256, Digest};
use serde::{Serialize, de::DeserializeOwned};
use snow::{Builder, HandshakeState, StatelessTransportState};
use std::{
    io::{self, BufReader, Read, Write},
    net::{Shutdown, TcpStream},
    sync::Arc,
    time::{Duration, Instant},
};

const PATTERN: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"unborder/1";
const TAG: usize = 16;
const MAX_FRAME: usize = u16::MAX as usize;
/// Whoever takes nothing for this long is gone, or does not want to read.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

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
    stream: BufReader<Incoming>,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    frame: Vec<u8>,
    plain: Vec<u8>,
}

/// The receiving side of a connection. The limit of a socket starts over with every byte that
/// arrives, so somebody who sends one now and then could keep us waiting forever. A deadline does
/// not move.
struct Incoming {
    stream: TcpStream,
    deadline: Option<Instant>,
}

impl Read for Incoming {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(deadline) = self.deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            // Less than a millisecond would mean no limit at all.
            let left = left.max(Duration::from_millis(1));
            self.stream.set_read_timeout(Some(left))?;
        }
        self.stream.read(buf)
    }
}

impl Link {
    /// Everything that is received has to be there by `deadline`, until `set_timeout` is called.
    pub fn connect(stream: TcpStream, me: &Identity, deadline: Instant) -> Result<Self> {
        Self::handshake(stream, me, true, deadline)
    }

    /// The same for a connection that somebody else has opened.
    pub fn accept(stream: TcpStream, me: &Identity, deadline: Instant) -> Result<Self> {
        Self::handshake(stream, me, false, deadline)
    }

    fn handshake(
        mut stream: TcpStream,
        me: &Identity,
        initiator: bool,
        deadline: Instant,
    ) -> Result<Self> {
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        let mut incoming = Incoming {
            stream: stream.try_clone()?,
            deadline: Some(deadline),
        };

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
                incoming.read_exact(&mut len)?;
                let len = u16::from_le_bytes(len) as usize;
                let mut frame = [0; 256];
                ensure!(len <= frame.len(), "oversized handshake");
                incoming.read_exact(&mut frame[..len])?;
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
                stream,
                noise: noise.clone(),
                nonce: 0,
                plain: Vec::new(),
                frame: Vec::new(),
            },
            rx: Receiver {
                stream: BufReader::with_capacity(MAX_FRAME + 2, incoming),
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

    /// For when sending has failed. Without this, the other end could go on talking to us
    /// although nothing we say gets there any more.
    pub fn abort(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

impl Receiver {
    /// Whatever comes after it in the same message is left out. So newer versions can add something
    /// that older ones do not know.
    pub fn recv<T: DeserializeOwned>(&mut self) -> Result<T> {
        let n = self.recv_plain()?;
        Ok(postcard::from_bytes(&self.plain[..n])?)
    }

    /// The same with something that may come after it.
    pub fn recv_with<T: DeserializeOwned, M: DeserializeOwned>(
        &mut self,
    ) -> Result<(T, Option<M>)> {
        let n = self.recv_plain()?;
        let (message, rest) = postcard::take_from_bytes(&self.plain[..n])?;
        let more = (!rest.is_empty()).then(|| postcard::from_bytes(rest));
        Ok((message, more.transpose()?))
    }

    /// Returns how long it is.
    fn recv_plain(&mut self) -> Result<usize> {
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
        Ok(n)
    }

    /// How long the other end may be silent from now on. There is no deadline after this.
    pub fn set_timeout(&mut self, timeout: Option<Duration>) -> Result<()> {
        let incoming = self.stream.get_mut();
        incoming.deadline = None;
        Ok(incoming.stream.set_read_timeout(timeout)?)
    }

    /// Nothing is received after this.
    pub fn set_deadline(&mut self, deadline: Instant) {
        self.stream.get_mut().deadline = Some(deadline);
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

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    fn pair() -> (Link, Link, Identity, Identity) {
        let (a, b) = (Identity::generate(), Identity::generate());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = b.clone();
        let t = thread::spawn(move || {
            Link::accept(listener.accept().unwrap().0, &server, soon()).unwrap()
        });
        let client = Link::connect(TcpStream::connect(addr).unwrap(), &a, soon()).unwrap();
        (client, t.join().unwrap(), a, b)
    }

    /// This is how newer versions can say more without confusing older ones.
    #[test]
    fn something_may_come_after_a_message() {
        let (mut client, mut server, ..) = pair();
        client.tx.send(&("old", 5_u32)).unwrap();
        assert_eq!(server.rx.recv::<String>().unwrap(), "old");
        client.tx.send(&("old", 5_u32)).unwrap();
        let (old, more) = server.rx.recv_with::<String, u32>().unwrap();
        assert_eq!((old.as_str(), more), ("old", Some(5)));
        client.tx.send(&"old").unwrap();
        let (old, more) = server.rx.recv_with::<String, u32>().unwrap();
        assert_eq!((old.as_str(), more), ("old", None));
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
    fn a_byte_now_and_then_does_not_push_back_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut slow = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let stream = listener.accept().unwrap().0;
        let start = Instant::now();
        let feeding = thread::spawn(move || {
            // The beginning of a message that would take a long time at this pace.
            while slow.write_all(&[32]).is_ok() && start.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(50));
            }
        });
        let deadline = start + Duration::from_millis(400);
        assert!(Link::accept(stream, &Identity::generate(), deadline).is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
        feeding.join().unwrap();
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
