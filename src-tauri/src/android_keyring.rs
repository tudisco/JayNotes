//! "Remember password" store for Android, where the `keyring` crate has no
//! backend and would silently fall back to an in-memory mock. Secrets live as
//! one file per entry in the app's private data dir, which Android sandboxes
//! to this app and encrypts at rest.
//
// ponytail: plain files in the app sandbox; wrap with an Android Keystore key
// (via JNI) if the threat model ever includes a rooted device.

use std::any::Any;
use std::fs;
use std::path::PathBuf;

use keyring::credential::{Credential, CredentialApi, CredentialBuilderApi, CredentialPersistence};
use keyring::Error;

/// Points `keyring::Entry` at `<dir>/<hex(service/user)>` files.
pub fn install(dir: PathBuf) {
    keyring::set_default_credential_builder(Box::new(Builder(dir)));
}

struct Builder(PathBuf);

impl CredentialBuilderApi for Builder {
    fn build(&self, _: Option<&str>, service: &str, user: &str) -> keyring::Result<Box<Credential>> {
        let name: String = format!("{service}/{user}")
            .bytes()
            .map(|b| format!("{b:02x}"))
            .collect();
        Ok(Box::new(FileCred(self.0.join(name))))
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn persistence(&self) -> CredentialPersistence {
        CredentialPersistence::UntilDelete
    }
}

#[derive(Debug)]
struct FileCred(PathBuf);

fn fail(e: std::io::Error) -> Error {
    Error::PlatformFailure(Box::new(e))
}

impl CredentialApi for FileCred {
    fn set_secret(&self, secret: &[u8]) -> keyring::Result<()> {
        if let Some(dir) = self.0.parent() {
            fs::create_dir_all(dir).map_err(fail)?;
        }
        fs::write(&self.0, secret).map_err(fail)
    }
    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        fs::read(&self.0).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Error::NoEntry,
            _ => fail(e),
        })
    }
    fn delete_credential(&self) -> keyring::Result<()> {
        fs::remove_file(&self.0).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Error::NoEntry,
            _ => fail(e),
        })
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}
