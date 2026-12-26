// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use ironrdp::connector::{ConnectorError, ConnectorErrorKind, ConnectorResult};
use ironrdp::pdu::{
    self, mcs,
    rdp::server_license::{
        LicenseHeader, PreambleType, ServerLicenseError, ServerLicenseRequest,
        cert::CertificateType,
    },
};
use ironrdp_core::{Decode as _, ReadCursor};
use ironrdp_tokio::{
    Framed, FramedRead, FramedWrite, StreamWrapper, TokioFramed, TokioStream, bytes::BytesMut,
};
use std::{error::Error as _, io, pin::Pin};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite};
use x509_cert::der::{Reader as _, SliceReader, asn1::UintRef};

// connect_finalize consumes the license request before returning its error. Observe
// complete PDUs in its own buffer, keeping only size metadata, never the payload.
pub(crate) struct Handshake<S> {
    transport: TokioStream<S>,
    license: Option<String>,
}

impl<S> Handshake<S> {
    pub(crate) fn start(stream: S, leftover: BytesMut) -> Framed<Self> {
        let observer = Self {
            transport: TokioStream::from_inner(stream),
            license: license_summary(&leftover),
        };
        Framed::new_with_leftover(observer, leftover)
    }

    pub(crate) fn finish<T>(
        framed: Framed<Self>,
        result: ConnectorResult<T>,
    ) -> ConnectorResult<(T, TokioFramed<S>)> {
        let (observer, leftover) = framed.into_inner();
        let outcome = result.map_err(|error| describe_error(error, observer.license.as_deref()))?;
        Ok((
            outcome,
            TokioFramed::new_with_leftover(observer.transport.into_inner(), leftover),
        ))
    }
}

// The adapter is scoped to negotiation. The active session gets the original
// transport and all unread bytes back, without an extra reader on its hot path.
impl<S> StreamWrapper for Handshake<S> {
    type InnerStream = Self;
    fn from_inner(inner: Self) -> Self {
        inner
    }
    fn into_inner(self) -> Self {
        self
    }
    fn get_inner(&self) -> &Self {
        self
    }
    fn get_inner_mut(&mut self) -> &mut Self {
        self
    }
}

impl<S: AsyncRead + Unpin + Send + Sync> FramedRead for Handshake<S> {
    type ReadFut<'a>
        = Pin<Box<dyn Future<Output = io::Result<usize>> + Send + Sync + 'a>>
    where
        S: 'a;

    fn read<'a>(&'a mut self, buf: &'a mut BytesMut) -> Self::ReadFut<'a> {
        Box::pin(async move {
            let n = self.transport.get_inner_mut().read_buf(buf).await?;
            if n != 0 && self.license.is_none() {
                self.license = license_summary(buf);
            }
            Ok(n)
        })
    }
}

impl<S: AsyncWrite + Unpin + Send + Sync> FramedWrite for Handshake<S> {
    type WriteAllFut<'a>
        = <TokioStream<S> as FramedWrite>::WriteAllFut<'a>
    where
        S: 'a;

    fn write_all<'a>(&'a mut self, buf: &'a [u8]) -> Self::WriteAllFut<'a> {
        self.transport.write_all(buf)
    }
}

fn license_summary(mut buf: &[u8]) -> Option<String> {
    while let Some(frame) = pdu::find_size(buf).ok()? {
        if frame.action != pdu::Action::X224 || frame.length == 0 {
            return None;
        }
        let (packet, rest) = buf.split_at_checked(frame.length)?;
        buf = rest;
        let Ok(data) = mcs::decode_send_data_indication(packet) else {
            continue;
        };
        let mut cursor = ReadCursor::new(data.user_data);
        let Ok(header) = LicenseHeader::decode(&mut cursor) else {
            continue;
        };
        if header.preamble_message_type != PreambleType::LicenseRequest {
            continue;
        }
        let request = ServerLicenseRequest::decode(header, &mut cursor).ok()?;
        let Some(cert) = request.server_certificate else {
            return Some("certificate omitted".into());
        };
        let mut summary = match &cert.certificate {
            CertificateType::Proprietary(cert) => {
                // IronRDP validates keylen == bitlen / 8 + 8 during decode.
                let padding = pdu::rdp::server_license::cert::RSA_KEY_PADDING_LENGTH as usize;
                let bits = cert.public_key.modulus.len().checked_sub(padding)? * 8;
                format!("proprietary certificate, declared {bits} bits")
            }
            CertificateType::X509(_) => "X.509 certificate".into(),
        };
        if let Ok(der) = cert.get_public_key()
            && let Some(bits) = modulus_bits(&der)
        {
            summary.push_str(&format!(", parsed {bits} bits"));
        }
        return Some(summary);
    }
    None
}

fn modulus_bits(der: &[u8]) -> Option<usize> {
    let mut reader = SliceReader::new(der).ok()?;
    reader
        .sequence(|seq| {
            let modulus = seq.decode::<UintRef<'_>>()?;
            let _ = seq.decode::<UintRef<'_>>()?;
            let bytes = modulus.as_bytes();
            Ok::<_, x509_cert::der::Error>(
                bytes.len() * 8 - bytes.first().map_or(0, |b| b.leading_zeros() as usize),
            )
        })
        .ok()
}

fn describe_error(error: ConnectorError, summary: Option<&str>) -> ConnectorError {
    const KNOWN_RSA_ERRORS: &[&str] = &[
        "RSA public key modulus is shorter than 512 bits",
        "RSA public key modulus is narrower than 64 bytes",
        "RSA public key modulus is not larger than the message",
    ];
    let Some(source) = error
        .source()
        .and_then(|e| e.downcast_ref::<ServerLicenseError>())
    else {
        return error;
    };
    if super::error_context(&error) != "ClientNewLicenseRequest" {
        return error;
    }
    // Do not forward arbitrary certificate parser messages or the duplicate IO source.
    let reason = match source {
        ServerLicenseError::IOError(e) if e.kind() == io::ErrorKind::InvalidData => {
            let msg = e.to_string();
            KNOWN_RSA_ERRORS
                .iter()
                .copied()
                .find(|known| *known == msg)
                .unwrap_or("license public key processing failed")
        }
        ServerLicenseError::InvalidX509Certificate { .. } => "invalid X.509 certificate",
        ServerLicenseError::InvalidRsaPublicKeyLength => "invalid RSA public key length",
        ServerLicenseError::IOError(_) => "license public key processing failed",
        _ => "could not construct the client license request",
    };
    let summary = summary.unwrap_or("certificate metadata unavailable");
    ConnectorError::new(
        "ClientNewLicenseRequest",
        ConnectorErrorKind::Reason(format!(
            "RDP licensing (ClientNewLicenseRequest; {summary}): {reason}"
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp::pdu::rdp::{
        headers::{BasicSecurityHeader, BasicSecurityHeaderFlags},
        server_license::{
            ClientNewLicenseRequest, LicensePdu, PreambleFlags, PreambleVersion, ProductInfo,
            ServerCertificate,
            cert::{ProprietaryCertificate, RsaPublicKey},
        },
    };
    use ironrdp_core::encode_vec;

    fn sample_license_request(mut modulus: Vec<u8>) -> ServerLicenseRequest {
        modulus.extend_from_slice(&[0; 8]);
        ServerLicenseRequest {
            license_header: LicenseHeader {
                security_header: BasicSecurityHeader {
                    flags: BasicSecurityHeaderFlags::LICENSE_PKT,
                },
                preamble_message_type: PreambleType::LicenseRequest,
                preamble_flags: PreambleFlags::empty(),
                preamble_version: PreambleVersion::V3,
                preamble_message_size: 0,
            },
            server_random: vec![0; 32],
            product_info: ProductInfo {
                version: 0x60000,
                company_name: "not-for-logs".into(),
                product_id: "test".into(),
            },
            server_certificate: Some(ServerCertificate {
                issued_permanently: true,
                certificate: CertificateType::Proprietary(ProprietaryCertificate {
                    public_key: RsaPublicKey {
                        public_exponent: 65537,
                        modulus,
                    },
                    signature: vec![0; 72],
                }),
            }),
            scope_list: vec![],
        }
    }

    #[test]
    fn xrdp_512_bit_declared_511_significant_bit_modulus_is_accepted() {
        // xrdp 0.9 sends a 64-byte (512-bit) proprietary certificate modulus whose MSB is clear.
        let request = sample_license_request(vec![0x7f; 64]);
        let (client_request, _) = ClientNewLicenseRequest::from_server_license_request(
            &request,
            &[0x11; 32],
            &[0x22; 48],
            "user",
            "host",
        )
        .expect("64-byte modulus with 511 significant bits should be accepted");
        assert_eq!(client_request.encrypted_premaster_secret.len(), 64 + 8);
    }

    #[tokio::test]
    async fn licensing_failure_reports_only_lengths_and_preserves_buffered_frames() {
        // Moduli narrower than 64 bytes (e.g. 256-bit / 32-byte) must still be rejected.
        let request = sample_license_request(vec![0x80; 32]);
        let Err(source) = ClientNewLicenseRequest::from_server_license_request(
            &request, &[0; 32], &[0; 48], "", "",
        ) else {
            panic!("narrow modulus accepted")
        };
        let error = ironrdp::connector::custom_err!("ClientNewLicenseRequest", source);
        let packet = encode_vec(&pdu::x224::X224(mcs::SendDataIndication {
            initiator_id: 1002,
            channel_id: 1003,
            user_data: encode_vec(&LicensePdu::from(request)).unwrap().into(),
        }))
        .unwrap();
        let mut framed = Handshake::start(&packet[3..], BytesMut::from(&packet[..3]));
        assert_eq!(
            framed.read_pdu().await.unwrap().1.as_ref(),
            packet.as_slice()
        );
        let Err(error) = Handshake::finish(framed, Err::<(), _>(error)) else {
            panic!("licensing rejection was lost");
        };
        assert_eq!(
            crate::connector_error_category(&error),
            crate::RemoteDesktopErrorCategory::Protocol
        );
        assert_eq!(
            crate::format_connector_error("RDP connection failed", &error),
            "RDP connection failed: RDP licensing (ClientNewLicenseRequest; proprietary certificate, declared 256 bits, parsed 256 bits): RSA public key modulus is narrower than 64 bytes"
        );
        // Zero modulus must also be rejected instead of panicking in modpow.
        let zero_request = sample_license_request(vec![0; 64]);
        assert!(
            ClientNewLicenseRequest::from_server_license_request(
                &zero_request,
                &[0; 32],
                &[0x01; 48],
                "",
                "",
            )
            .is_err()
        );
        // Leave room for the socket read to include bytes beyond the first frame.
        let mut buffered = BytesMut::with_capacity(packet.len() + 4);
        buffered.extend_from_slice(&packet[..3]);
        let mut tail = packet[3..].to_vec();
        tail.extend_from_slice(b"next");
        let mut framed = Handshake::start(tail.as_slice(), buffered);
        framed.read_pdu().await.unwrap();
        assert_eq!(framed.peek(), b"next");
        let (_, active) = Handshake::finish(framed, Ok(())).unwrap();
        assert_eq!(active.peek(), b"next");
    }
}
