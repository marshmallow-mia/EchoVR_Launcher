//! The key a headset's Echo VR is signed with.
//!
//! Android installs an app over the one that is there only when both are signed with the
//! same key, so each headset has one key that every Echo VR put on it uses. It is kept as
//! text (PEM: the private key and its certificate), in the form the EchoVR Installer app
//! keeps it in too. The private key is never logged and never kept on the PC.

use anyhow::{Context, Result};
use rsa::pkcs1v15;
use rsa::pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey, LineEnding};
use rsa::signature::{RandomizedSigner, SignatureEncoding};
use rsa::{PrivateKey, PublicKey};
use sha2::Sha256;
use x509_cert::builder::{profile::BuilderProfile, Builder, CertificateBuilder};
use x509_cert::der::{Decode, DecodePem, Encode, EncodePem};
use x509_cert::ext::Extension;
use x509_cert::name::Name;
use x509_cert::spki::{SubjectPublicKeyInfo, SubjectPublicKeyInfoRef};
use x509_cert::{Certificate, TbsCertificate};

const KEY: &str = "PRIVATE KEY";
const CERTIFICATE: &str = "CERTIFICATE";
/// What the key's file says to whoever opens it.
const NOTE: &str = "The key this headset's Echo VR is signed with.\n\
    Keep this file: without it, Echo VR has to be uninstalled before it can be installed again. Don't share it.\n";

pub struct SigningKey {
    private: PrivateKey,
    /// The certificate and the public key, as Android compares them (DER).
    certificate: Vec<u8>,
    public: Vec<u8>,
}

impl std::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SigningKey")
    }
}

/// A certificate that signs itself, with nothing in it but a name: all Android needs.
struct SelfSigned(Name);

impl BuilderProfile for SelfSigned {
    fn get_issuer(&self, subject: &Name) -> Name {
        subject.clone()
    }

    fn get_subject(&self) -> Name {
        self.0.clone()
    }

    fn build_extensions(
        &self,
        _: SubjectPublicKeyInfoRef<'_>,
        _: SubjectPublicKeyInfoRef<'_>,
        _: &TbsCertificate,
    ) -> x509_cert::builder::Result<Vec<Extension>> {
        Ok(Vec::new())
    }
}

/// The PEM block of `kind` in `text`, with its first and last line.
fn block<'a>(text: &'a str, kind: &str) -> Option<&'a str> {
    let (begin, end) = (
        format!("-----BEGIN {kind}-----"),
        format!("-----END {kind}-----"),
    );
    let from = text.find(&begin)?;
    let len = text[from..].find(&end)? + end.len();
    Some(&text[from..from + len])
}

impl SigningKey {
    /// A new key with a certificate of its own.
    pub fn generate() -> Result<SigningKey> {
        use x509_cert::der::asn1::{GeneralizedTime, UtcTime};
        use x509_cert::der::DateTime;
        use x509_cert::time::{Time, Validity};
        let mut rng = rand::rng();
        let private = PrivateKey::new(&mut rng, 2048).context("couldn't make a key")?;
        let public = PublicKey::from(&private).to_public_key_der()?;
        let signer = pkcs1v15::SigningKey::<Sha256>::new(private.clone());
        // Android doesn't look at the dates, other tools do: valid long before and after.
        let validity = Validity::new(
            Time::UtcTime(UtcTime::from_date_time(DateTime::new(
                2020, 1, 1, 0, 0, 0,
            )?)?),
            Time::GeneralTime(GeneralizedTime::from_date_time(DateTime::new(
                2099, 12, 31, 0, 0, 0,
            )?)),
        );
        let subject: Name = "CN=Echo VR on this Quest".parse()?;
        let certificate = CertificateBuilder::new(
            SelfSigned(subject),
            x509_cert::serial_number::SerialNumber::from(rand::random::<u32>()),
            validity,
            SubjectPublicKeyInfo::from_der(public.as_bytes())?,
        )?
        .build::<_, pkcs1v15::Signature>(&signer)?
        .to_der()?;
        Ok(SigningKey {
            private,
            certificate,
            public: public.into_vec(),
        })
    }

    /// The key in the text of its file; `None` when it is damaged or its two halves don't
    /// belong together.
    pub fn from_pem(text: &str) -> Option<SigningKey> {
        // Lines as every PEM reader takes them, whoever wrote the file.
        let text = text.replace("\r\n", "\n");
        let private = PrivateKey::from_pkcs8_pem(block(&text, KEY)?).ok()?;
        let public = PublicKey::from(&private).to_public_key_der().ok()?;
        let certificate = Certificate::from_pem(block(&text, CERTIFICATE)?).ok()?;
        let named = certificate.tbs_certificate().subject_public_key_info();
        (named.to_der().ok()? == public.as_bytes()).then_some(SigningKey {
            private,
            certificate: certificate.to_der().ok()?,
            public: public.into_vec(),
        })
    }

    /// The text of the key's file. Holds the private key.
    pub fn to_pem(&self) -> Result<String> {
        let private = self.private.to_pkcs8_pem(LineEnding::LF)?;
        let certificate = Certificate::from_der(&self.certificate)?.to_pem(LineEnding::LF)?;
        Ok(format!("{NOTE}{}{certificate}", private.as_str()))
    }

    /// The signer's certificate (DER).
    pub fn certificate(&self) -> &[u8] {
        &self.certificate
    }

    /// The public key (DER, SubjectPublicKeyInfo).
    pub fn public(&self) -> &[u8] {
        &self.public
    }

    /// `data`'s signature: RSA PKCS#1 v1.5 over its SHA-256.
    pub fn sign(&self, data: &[u8]) -> Result<Vec<u8>> {
        let signer = pkcs1v15::SigningKey::<Sha256>::new(self.private.clone());
        Ok(signer.try_sign_with_rng(&mut rand::rng(), data)?.to_vec())
    }
}

/// Pure: whether `signature` is `data`'s by the key `public` (DER).
pub fn verify(public: &[u8], data: &[u8], signature: &[u8]) -> bool {
    use rsa::pkcs8::DecodePublicKey;
    use rsa::signature::Verifier;
    let Ok(key) = PublicKey::from_public_key_der(public) else {
        return false;
    };
    let Ok(signature) = pkcs1v15::Signature::try_from(signature) else {
        return false;
    };
    pkcs1v15::VerifyingKey::<Sha256>::new(key)
        .verify(data, &signature)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_survives_its_file() {
        let key = SigningKey::generate().unwrap();
        let pem = key.to_pem().unwrap();
        for text in [pem.clone(), pem.replace('\n', "\r\n")] {
            let back = SigningKey::from_pem(&text).unwrap();
            assert_eq!(back.certificate(), key.certificate());
            assert_eq!(back.public(), key.public());
            let sig = back.sign(b"echo").unwrap();
            assert!(verify(key.public(), b"echo", &sig));
            assert!(!verify(key.public(), b"ech0", &sig));
        }
        assert_eq!(format!("{key:?}"), "SigningKey", "never the key itself");
    }

    #[test]
    fn a_damaged_or_mixed_file_is_no_key() {
        let (a, b) = (
            SigningKey::generate().unwrap().to_pem().unwrap(),
            SigningKey::generate().unwrap().to_pem().unwrap(),
        );
        assert!(SigningKey::from_pem("").is_none());
        assert!(SigningKey::from_pem(&a[..a.len() / 2]).is_none());
        let mixed = format!(
            "{}\n{}\n",
            block(&a, KEY).unwrap(),
            block(&b, CERTIFICATE).unwrap()
        );
        assert!(SigningKey::from_pem(&mixed).is_none());
    }
}
