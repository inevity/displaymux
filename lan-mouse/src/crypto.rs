use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

use sha2::{Digest, Sha256};
use thiserror::Error;
use webrtc_dtls::crypto::Certificate;

use lan_mouse_clipboard::TlsIdentity;

use crate::private_fs;

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Dtls(#[from] webrtc_dtls::Error),
    #[error(transparent)]
    ClipboardTls(#[from] lan_mouse_clipboard::TlsError),
}

pub fn generate_fingerprint(cert: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(cert);
    let bytes = hash
        .finalize()
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>();
    bytes.join(":").to_lowercase()
}

pub fn certificate_fingerprint(cert: &Certificate) -> String {
    let certificate = cert.certificate.first().expect("certificate missing");
    generate_fingerprint(certificate)
}

pub fn clipboard_tls_identity(cert: &Certificate) -> Result<TlsIdentity, Error> {
    TlsIdentity::new(
        cert.certificate.clone(),
        cert.private_key.serialized_der.clone(),
    )
    .map_err(Into::into)
}

/// load certificate from file
pub fn load_certificate(path: &Path) -> Result<Certificate, Error> {
    let f = File::open(path)?;

    let mut reader = BufReader::new(f);
    let mut pem = String::new();
    reader.read_to_string(&mut pem)?;
    Ok(Certificate::from_pem(pem.as_str())?)
}

pub(crate) fn load_or_generate_key_and_cert(path: &Path) -> Result<Certificate, Error> {
    if path.exists() && path.is_file() {
        Ok(load_certificate(path)?)
    } else {
        match generate_key_and_cert(path) {
            Ok(cert) => Ok(cert),
            Err(Error::Io(err)) if err.kind() == io::ErrorKind::AlreadyExists => {
                load_certificate(path)
            }
            Err(err) => Err(err),
        }
    }
}

pub(crate) fn generate_key_and_cert(path: &Path) -> Result<Certificate, Error> {
    let cert = Certificate::generate_self_signed(["ignored".to_owned()])?;
    let serialized = cert.serialize_pem();
    if let Some(parent) = path.parent() {
        private_fs::create_private_dir_all(parent)?;
    }
    let f = private_fs::create_new_private_file(path, 0o400)?;
    let mut writer = BufWriter::new(f);
    writer.write_all(serialized.as_bytes())?;
    writer.flush()?;
    Ok(cert)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dtls_certificate_converts_to_clipboard_tls_identity() {
        let certificate = Certificate::generate_self_signed(["clipboard-test".to_string()])
            .expect("test certificate");

        let identity = clipboard_tls_identity(&certificate).expect("clipboard identity");

        assert_eq!(identity.certificates(), certificate.certificate.as_slice());
        assert_eq!(
            identity.fingerprint().to_string(),
            certificate_fingerprint(&certificate)
        );
    }

    #[test]
    fn generate_key_and_cert_refuses_to_overwrite_existing_file() {
        use std::env;
        use std::fs;
        use std::sync::atomic::{AtomicU64, Ordering};

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "lan-mouse-crypto-test-existing-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let cert_path = root.join("nested").join("lan-mouse.pem");

        let first = generate_key_and_cert(&cert_path).expect("initial cert generation");
        assert!(matches!(
            generate_key_and_cert(&cert_path),
            Err(Error::Io(ref io_err)) if io_err.kind() == io::ErrorKind::AlreadyExists
        ));

        let loaded = load_or_generate_key_and_cert(&cert_path).expect("load existing cert");
        assert_eq!(
            certificate_fingerprint(&first),
            certificate_fingerprint(&loaded)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn generate_key_and_cert_enforces_owner_only_permissions() {
        use std::env;
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "lan-mouse-crypto-test-perms-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let parent_dir = root.join("private-dir");
        let cert_path = parent_dir.join("lan-mouse.pem");

        generate_key_and_cert(&cert_path).expect("cert generation");

        let dir_mode = fs::metadata(&parent_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            dir_mode & 0o077,
            0,
            "parent dir should have no group/other bits, got {dir_mode:o}"
        );
        assert_eq!(dir_mode, 0o700);

        let file_mode = fs::metadata(&cert_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            file_mode & 0o077,
            0,
            "cert file should have no group/other bits, got {file_mode:o}"
        );
        assert_eq!(file_mode, 0o400);

        let _ = fs::remove_dir_all(&root);
    }
}
