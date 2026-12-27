//! A registration trusts one leaf. Only after matching its DER digest do
//! we use that leaf as the sole WebPKI trust anchor for the service name.
use rustls::{
    ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme,
    client::{
        WebPkiServerVerifier,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::{CryptoProvider, aws_lc_rs, verify_tls13_signature},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tracti_model::jobs::JOBS_TLS_NAME;

struct Pinned {
    digest: [u8; 32],
    provider: Arc<CryptoProvider>,
}
impl std::fmt::Debug for Pinned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pinned")
    }
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if !intermediates.is_empty() || Sha256::digest(leaf)[..] != self.digest {
            return Err(Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ));
        }
        let mut roots = RootCertStore::empty();
        roots.add(leaf.clone().into_owned())?;
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), self.provider.clone())
            .build()
            .map_err(|_| Error::General("invalid jobs trust anchor".into()))?
            .verify_server_cert(leaf, &[], &name(), &[], now)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        leaf: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        if signature.scheme != SignatureScheme::ECDSA_NISTP256_SHA256 {
            return Err(Error::General(
                "unsupported jobs handshake signature".into(),
            ));
        }
        verify_tls13_signature(
            message,
            leaf,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("jobs requires TLS 1.3".into()))
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ECDSA_NISTP256_SHA256]
    }
}

pub(super) fn name() -> ServerName<'static> {
    JOBS_TLS_NAME.try_into().expect("fixed jobs service name")
}
pub(super) fn config(digest: [u8; 32]) -> Result<Arc<ClientConfig>, Error> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned { digest, provider }))
        .with_no_client_auth();
    config.resumption = rustls::client::Resumption::disabled();
    config.enable_early_data = false;
    Ok(Arc::new(config))
}

#[test]
fn only_the_advertised_scheme_can_verify_certificate_verify() {
    use rustls::{internal::msgs::codec::Codec, pki_types::PrivatePkcs8KeyDer};
    let provider = Arc::new(aws_lc_rs::default_provider());
    let msg = b"synthetic handshake";
    for (algorithm, scheme, allowed) in [
        (
            &rcgen::PKCS_ECDSA_P256_SHA256,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            true,
        ),
        (
            &rcgen::PKCS_ECDSA_P384_SHA384,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            false,
        ),
    ] {
        let key = rcgen::KeyPair::generate_for(algorithm).unwrap();
        let cert = rcgen::CertificateParams::new(vec![JOBS_TLS_NAME.into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let verifier = Pinned {
            digest: Sha256::digest(cert.der()).into(),
            provider: provider.clone(),
        };
        let signer = provider
            .key_provider
            .load_private_key(PrivatePkcs8KeyDer::from(key.serialize_der()).into())
            .unwrap();
        let bytes = signer.choose_scheme(&[scheme]).unwrap().sign(msg).unwrap();
        let mut wire = scheme.get_encoding();
        (bytes.len() as u16).encode(&mut wire);
        wire.extend(bytes);
        let mut proof = DigitallySignedStruct::read_bytes(&wire).unwrap();
        assert_eq!(
            verifier
                .verify_tls13_signature(msg, cert.der(), &proof)
                .is_ok(),
            allowed
        );
        proof.scheme = SignatureScheme::ED25519;
        assert!(
            verifier
                .verify_tls13_signature(msg, cert.der(), &proof)
                .is_err()
        );
    }
}
