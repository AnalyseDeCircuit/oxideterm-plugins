// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use super::*;
use eax::{
    Eax,
    aead::{AeadInPlace, KeyInit, generic_array::GenericArray},
};
use rand_core::OsRng;
use rsa::{
    BigUint, Pkcs1v15Encrypt, RsaPrivateKey, RsaPublicKey,
    traits::PublicKeyParts as _,
};
use sha1::Sha1;

pub(super) struct ServerKey {
    pub(super) wire: Vec<u8>,
    key: RsaPublicKey,
}
fn protocol() -> VncError {
    VncError::protocol("Invalid VNC RSA-AES handshake.")
}
fn io_error(e: io::Error) -> VncError {
    map_io_error("VNC RSA-AES I/O failed", e)
}
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
fn biguint_be_padded(value: &BigUint, len: usize) -> VncResult<Vec<u8>> {
    let raw = value.to_bytes_be();
    if raw.len() > len {
        return Err(protocol());
    }
    let mut out = vec![0u8; len];
    out[len - raw.len()..].copy_from_slice(&raw);
    Ok(out)
}
impl ServerKey {
    pub(super) fn read(stream: &mut impl Read) -> VncResult<Self> {
        let bits = read_be_u32(stream).map_err(io_error)?;
        if !(2048..=8192).contains(&bits) {
            return Err(VncError::security("Unsupported VNC server RSA key size."));
        }
        let size = bits.div_ceil(8) as usize;
        let mut wire = bits.to_be_bytes().to_vec();
        wire.resize(4 + 2 * size, 0);
        stream.read_exact(&mut wire[4..]).map_err(io_error)?;
        let n = BigUint::from_bytes_be(&wire[4..4 + size]);
        let e = BigUint::from_bytes_be(&wire[4 + size..]);
        if n.bits() != usize::try_from(bits).unwrap_or(0)
            || wire[4 + size - 1] & 1 == 0
            || wire[4 + 2 * size - 1] & 1 == 0
            || e.bits() < 2
            || e.bits() > 32
        {
            return Err(protocol());
        }
        Ok(Self {
            wire,
            key: RsaPublicKey::new(n, e).map_err(|_| protocol())?,
        })
    }
}

fn digest(large: bool, first: &[u8], second: &[u8]) -> VncResult<Zeroizing<Vec<u8>>> {
    if large {
        let mut hash = Sha256::new();
        hash.update(first);
        hash.update(second);
        Ok(Zeroizing::new(hash.finalize().to_vec()))
    } else {
        let mut hash = Sha1::new();
        hash.update(first);
        hash.update(second);
        Ok(Zeroizing::new(hash.finalize().to_vec()))
    }
}

pub(super) fn authenticate(
    mut stream: Box<dyn VncTransport>,
    server: ServerKey,
    method: VncSecuritySelection,
    user: Option<&str>,
    pass: Option<&RemoteDesktopSecret>,
) -> VncResult<Box<dyn VncTransport>> {
    let large = matches!(
        method,
        VncSecuritySelection::Ra256 | VncSecuritySelection::Ra256Ne
    );
    let secret_len = if large { 32 } else { 16 };
    let pass = pass.ok_or_else(|| VncError::authentication("VNC RSA-AES requires a password."))?;
    let client = RsaPrivateKey::new(&mut OsRng, 2048)
        .map_err(|_| VncError::security("Unable to create VNC client RSA key."))?;
    let bytes = client.size();
    let mut client_wire = (client.n().bits() as u32).to_be_bytes().to_vec();
    for part in [client.n(), client.e()] {
        client_wire.extend(biguint_be_padded(part, bytes)?);
    }
    stream.write_all(&client_wire).map_err(io_error)?;
    let mut client_random = Zeroizing::new(vec![0; secret_len]);
    getrandom::fill(&mut client_random).map_err(|_| protocol())?;
    let encrypted = server
        .key
        .encrypt(&mut OsRng, Pkcs1v15Encrypt, &client_random)
        .map_err(|_| protocol())?;
    stream
        .write_all(&(encrypted.len() as u16).to_be_bytes())
        .and_then(|()| stream.write_all(&encrypted))
        .map_err(io_error)?;
    if usize::from(read_be_u16(&mut stream).map_err(io_error)?) != bytes {
        return Err(protocol());
    }
    let ciphertext = read_exact_vec(&mut stream, bytes).map_err(io_error)?;
    let server_random = Zeroizing::new(
        client
            .decrypt(Pkcs1v15Encrypt, &ciphertext)
            .map_err(|_| protocol())?,
    );
    if server_random.len() != secret_len {
        return Err(protocol());
    }
    let incoming = digest(large, &client_random, &server_random)?;
    let outgoing = digest(large, &server_random, &client_random)?;
    let mut records = Records::new(stream, &incoming[..secret_len], &outgoing[..secret_len]);
    records
        .write_all(&digest(large, &client_wire, &server.wire)?)
        .map_err(io_error)?;
    let expected = digest(large, &server.wire, &client_wire)?;
    let received = read_exact_vec(&mut records, expected.len()).map_err(io_error)?;
    if !constant_time_eq(&expected, &received) {
        return Err(VncError::certificate(
            "VNC RSA-AES server key confirmation failed.",
        ));
    }
    let user = match read_u8(&mut records).map_err(io_error)? {
        1 => user
            .filter(|s| !s.is_empty())
            .ok_or_else(|| VncError::authentication("VNC server requires a username."))?,
        2 => "",
        _ => return Err(protocol()),
    };
    let mut fields = Zeroizing::new(Vec::new());
    for s in [user, pass.expose_secret()] {
        fields.push(
            u8::try_from(s.len()).map_err(|_| {
                VncError::authentication("VNC RSA-AES credentials exceed 255 bytes.")
            })?,
        );
        fields.extend_from_slice(s.as_bytes());
    }
    records.write_all(&fields).map_err(io_error)?;
    if matches!(
        method,
        VncSecuritySelection::Ra2Ne | VncSecuritySelection::Ra256Ne
    ) {
        if records.plain.len() != records.offset {
            return Err(protocol());
        }
        return Ok(records.stream);
    }
    Ok(Box::new(records))
}

enum Cipher {
    Small(Eax<aes08::Aes128>),
    Large(Eax<aes08::Aes256>),
}
impl Cipher {
    fn new(k: &[u8]) -> Self {
        if k.len() == 16 {
            Self::Small(Eax::new_from_slice(k).unwrap())
        } else {
            Self::Large(Eax::new_from_slice(k).unwrap())
        }
    }
}

struct Records {
    stream: Box<dyn VncTransport>,
    input: Cipher,
    output: Cipher,
    receive_nonce: u128,
    send_nonce: u128,
    record: Vec<u8>,
    used: usize,
    plain: Zeroizing<Vec<u8>>,
    offset: usize,
}
impl Records {
    fn new(stream: Box<dyn VncTransport>, rx: &[u8], tx: &[u8]) -> Self {
        Self {
            stream,
            input: Cipher::new(rx),
            output: Cipher::new(tx),
            receive_nonce: 0,
            send_nonce: 0,
            record: vec![0; 2],
            used: 0,
            plain: Zeroizing::new(Vec::new()),
            offset: 0,
        }
    }
    fn receive(&mut self) -> io::Result<()> {
        // The event loop probes for a message with a nonblocking read. Keep a partial
        // header or ciphertext across WouldBlock; never expose unauthenticated bytes.
        loop {
            while self.used < self.record.len() {
                let n = self.stream.read(&mut self.record[self.used..])?;
                if n == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                self.used += n;
            }
            if self.record.len() != 2 {
                break;
            }
            let length = u16::from_be_bytes([self.record[0], self.record[1]]);
            self.record.resize(2 + usize::from(length) + 16, 0);
        }
        let (header, body) = self.record.split_at_mut(2);
        let (data, tag) = body.split_at_mut(body.len() - 16);
        let nonce = self.receive_nonce.to_le_bytes();
        let nonce = GenericArray::from_slice(&nonce);
        let tag = GenericArray::from_slice(tag);
        match &self.input {
            Cipher::Small(c) => c.decrypt_in_place_detached(nonce, header, data, tag),
            Cipher::Large(c) => c.decrypt_in_place_detached(nonce, header, data, tag),
        }
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "VNC RSA-AES record authentication failed",
            )
        })?;
        self.receive_nonce = self
            .receive_nonce
            .checked_add(1)
            .ok_or(io::ErrorKind::InvalidData)?;
        self.plain.zeroize();
        self.plain.extend_from_slice(data);
        data.zeroize();
        self.offset = 0;
        self.record.truncate(2);
        self.used = 0;
        Ok(())
    }
}
impl Read for Records {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while self.offset == self.plain.len() {
            self.receive()?;
        }
        let n = out.len().min(self.plain.len() - self.offset);
        out[..n].copy_from_slice(&self.plain[self.offset..self.offset + n]);
        self.offset += n;
        Ok(n)
    }
}
impl Write for Records {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        if src.is_empty() {
            return Ok(0);
        }
        let n = src.len().min(8192);
        let header = (n as u16).to_be_bytes();
        let mut buf = Zeroizing::new(src[..n].to_vec());
        let nonce = self.send_nonce.to_le_bytes();
        let nonce = GenericArray::from_slice(&nonce);
        let tag = match &self.output {
            Cipher::Small(c) => c.encrypt_in_place_detached(nonce, &header, &mut buf),
            Cipher::Large(c) => c.encrypt_in_place_detached(nonce, &header, &mut buf),
        }
        .map_err(|_| io::ErrorKind::InvalidData)?;
        self.send_nonce = self
            .send_nonce
            .checked_add(1)
            .ok_or(io::ErrorKind::InvalidData)?;
        let mut record = Vec::with_capacity(n + 18);
        record.extend_from_slice(&header);
        record.extend_from_slice(&buf);
        record.extend_from_slice(&tag);
        self.stream.write_all(&record)?;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}
impl VncTransport for Records {
    fn shutdown_transport(&self) {
        self.stream.shutdown_transport()
    }
    fn set_phase_timeout(&mut self, t: Option<Duration>) {
        self.stream.set_phase_timeout(t)
    }
    fn set_read_poll_interval(&mut self, t: Duration) -> io::Result<()> {
        self.stream.set_read_poll_interval(t)
    }
    fn set_nonblocking(&mut self, b: bool) -> io::Result<()> {
        self.stream.set_nonblocking(b)
    }
    fn wait_readable_or_wake(&mut self, w: &VncIoWaker) -> io::Result<()> {
        if self.offset < self.plain.len() {
            Ok(())
        } else {
            self.stream.wait_readable_or_wake(w)
        }
    }
    fn peer_certificate_der(&self) -> VncResult<Option<Vec<u8>>> {
        Ok(None)
    }
}
