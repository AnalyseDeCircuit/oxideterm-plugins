// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use super::*;
use aes::Aes128;
use crypto_bigint::{BoxedUint, Odd};
use md5::Md5;

// Both schemes authenticate a user; neither authenticates the server or encrypts the desktop.
pub(super) fn authenticate(
    stream: &mut Box<dyn VncTransport>,
    scheme: VncSecuritySelection,
    username: &str,
    password: &RemoteDesktopSecret,
) -> VncResult<()> {
    let ard = scheme == VncSecuritySelection::Ard;
    let (generator, len) = if ard {
        let generator = read_be_u16(stream)
            .map_err(io_error)?
            .to_be_bytes()
            .to_vec();
        let len = usize::from(read_be_u16(stream).map_err(io_error)?);
        if !(64..=512).contains(&len) {
            return Err(VncError::protocol("Invalid ARD DH key size."));
        }
        (generator, len)
    } else {
        (
            read_exact_array::<8, _>(stream).map_err(io_error)?.to_vec(),
            8,
        )
    };
    let modulus = read_exact_vec(stream, len).map_err(io_error)?;
    let peer = read_exact_vec(stream, len).map_err(io_error)?;
    let bits = (len * 8) as u32;
    let number = |b: &[u8]| {
        BoxedUint::from_be_slice(b, bits).map_err(|_| VncError::protocol("Invalid VNC DH integer."))
    };
    let p = number(&modulus)?;
    let g = number(&generator)?;
    let y = number(&peer)?;
    let one = BoxedUint::one_with_precision(bits);
    if p <= one
        || modulus[len - 1] & 1 == 0
        || g <= one
        || y <= one
        || g >= p.wrapping_sub(&one)
        || y >= p.wrapping_sub(&one)
    {
        return Err(VncError::protocol("Invalid VNC DH parameters."));
    }
    let modulus = Odd::new(p).unwrap();
    let mut random = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *random)
        .map_err(|_| VncError::authentication("System random source unavailable."))?;
    random[0] |= 0x80;
    let secret =
        Zeroizing::new(BoxedUint::from_be_slice(&random[..], 256).expect("32-byte exponent"));
    let public = g.pow_mod(&secret, &modulus).to_be_bytes();
    let shared_number = Zeroizing::new(y.pow_mod(&secret, &modulus));
    if *shared_number <= one {
        return Err(VncError::protocol("Invalid VNC shared secret."));
    }
    let shared = Zeroizing::new(shared_number.to_be_bytes());
    let shared = &shared[shared.len() - len..];
    let public = &public[public.len() - len..];
    if ard {
        let mut fields = Zeroizing::new([0u8; 128]);
        getrandom::fill(&mut *fields)
            .map_err(|_| VncError::authentication("System random source unavailable."))?;
        field(&mut fields[..64], username)?;
        field(&mut fields[64..], password.expose_secret())?;
        let key = Zeroizing::new(<[u8; 16]>::from(Md5::digest(shared)));
        let aes = Aes128::new_from_slice(&key[..]).expect("MD5 digest length");
        for block in fields.chunks_exact_mut(16) {
            aes.encrypt_block(block.try_into().expect("AES block"));
        }
        stream.write_all(&fields[..]).map_err(io_error)?;
        stream.write_all(public).map_err(io_error)?;
    } else {
        let mut name = Zeroizing::new([0u8; 256]);
        let mut pass = Zeroizing::new([0u8; 64]);
        field(&mut name[..], username)?;
        field(&mut pass[..], password.expose_secret())?;
        let mut key = Zeroizing::new([0u8; 8]);
        for (dst, b) in key.iter_mut().zip(shared) {
            *dst = b.reverse_bits();
        }
        let des = Des::new_from_slice(&key[..]).expect("8-byte DES key");
        for buf in [&mut name[..], &mut pass[..]] {
            let mut iv = Zeroizing::new(<[u8; 8]>::try_from(shared).expect("MS-Logon key length"));
            for block in buf.chunks_exact_mut(8) {
                for (b, v) in block.iter_mut().zip(iv.iter()) {
                    *b ^= *v;
                }
                des.encrypt_block(block.try_into().expect("DES block"));
                iv.copy_from_slice(block);
            }
        }
        stream.write_all(public).map_err(io_error)?;
        stream.write_all(&name[..]).map_err(io_error)?;
        stream.write_all(&pass[..]).map_err(io_error)?;
    }
    Ok(())
}

fn field(dst: &mut [u8], value: &str) -> VncResult<()> {
    if value.len() >= dst.len() || value.contains('\0') {
        return Err(VncError::authentication(
            "Credential does not fit the VNC authentication format.",
        ));
    }
    dst[..value.len()].copy_from_slice(value.as_bytes());
    dst[value.len()] = 0;
    Ok(())
}
fn io_error(e: io::Error) -> VncError {
    map_io_error("VNC authentication exchange failed", e)
}
