pub mod codex;

#[cfg(feature = "keychain")]
use std::io;

#[cfg(feature = "keychain")]
pub struct Keychain(keyring::Entry);

#[cfg(feature = "keychain")]
impl Keychain {
    pub fn new(service: &str, account: &str) -> io::Result<Self> {
        keyring::Entry::new(service, account)
            .map(Self)
            .map_err(|_| io::Error::other("OS keychain unavailable"))
    }

    pub fn get(&self) -> io::Result<String> {
        self.0.get_password().map_err(|error| match error {
            keyring::Error::NoEntry => io::Error::new(
                io::ErrorKind::NotFound,
                "credential missing from OS keychain",
            ),
            _ => io::Error::other("could not read credential from OS keychain"),
        })
    }

    pub fn set(&self, value: &str) -> io::Result<()> {
        self.0
            .set_password(value)
            .map_err(|_| io::Error::other("could not save credential in OS keychain"))
    }

    pub fn delete(&self) -> io::Result<()> {
        self.0
            .delete_credential()
            .map_err(|_| io::Error::other("could not delete credential from OS keychain"))
    }
}
