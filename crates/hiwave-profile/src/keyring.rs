//! The profile's key in the user's keyring, through the Secret Service on the session bus (GNOME Keyring, KWallet and
//! others answer there). The key travels encrypted over the bus. Where nothing answers there is no key, and so nothing
//! is saved: it is never kept in a file beside the cookies.

use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;

use rand::RngCore;
use secret_service::blocking::SecretService;
use secret_service::{EncryptionType, Error};

use crate::KeySource;

const LABEL: &str = "HiWave Safe Storage";
/// What the key is found by.
const ATTRIBUTES: [(&str, &str); 2] = [("application", "hiwave"), ("purpose", "profile")];
/// How long a keyring may take that has nothing to ask.
const ANSWER: Duration = Duration::from_secs(5);
/// How long the person may take to unlock theirs. The window is not up before that.
const UNLOCK: Duration = Duration::from_secs(60);

/// The key kept in the user's keyring, made on first use: 32 random bytes.
pub struct SecretServiceKey;

impl KeySource for SecretServiceKey {
    fn key(&self) -> Result<[u8; 32], String> {
        // On a thread of its own: a call on the bus has no limit of its own, and the app does not start without an answer.
        let (tx, answers) = mpsc::channel();
        std::thread::Builder::new()
            .name("keyring".into())
            .spawn(move || {
                let key = key_from(&UserKeyring { news: tx.clone() });
                let _ = tx.send(News::Key(key));
            })
            .map_err(|e| format!("no thread for the keyring ({e})"))?;
        let mut limit = ANSWER;
        loop {
            match answers.recv_timeout(limit) {
                Ok(News::Key(key)) => return key,
                Ok(News::Unlocking) => limit = UNLOCK,
                Err(RecvTimeoutError::Timeout) => return Err("the keyring did not answer in time".into()),
                Err(RecvTimeoutError::Disconnected) => return Err("the keyring could not be asked".into()),
            }
        }
    }
}

enum News {
    /// The person is asked to unlock the keyring.
    Unlocking,
    Key(Result<[u8; 32], String>),
}

/// A keyring as far as one key goes.
trait Keyring {
    fn find(&self) -> Result<Option<Vec<u8>>, String>;
    fn store(&self, key: &[u8; 32]) -> Result<(), String>;
}

fn key_from(keyring: &dyn Keyring) -> Result<[u8; 32], String> {
    const WRONG: &str = "the keyring's key is not 32 bytes";
    if let Some(bytes) = keyring.find()? {
        return bytes.try_into().map_err(|_| WRONG.to_string());
    }
    let mut key = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut key);
    keyring.store(&key)?;
    // What the keyring has now is the key: cookies written with one it did not keep could not be read again.
    let kept = keyring.find()?.ok_or("the keyring did not keep the key")?;
    kept.try_into().map_err(|_| WRONG.to_string())
}

struct UserKeyring {
    news: Sender<News>,
}

impl UserKeyring {
    fn connect(&self) -> Result<SecretService<'static>, String> {
        SecretService::connect(EncryptionType::Dh).map_err(reason)
    }
}

impl Keyring for UserKeyring {
    fn find(&self) -> Result<Option<Vec<u8>>, String> {
        let service = self.connect()?;
        let found = service.search_items(HashMap::from(ATTRIBUTES)).map_err(reason)?;
        let Some(item) = found.unlocked.first().or(found.locked.first()) else {
            return Ok(None);
        };
        if item.is_locked().map_err(reason)? {
            let _ = self.news.send(News::Unlocking);
            item.unlock().map_err(reason)?;
        }
        item.get_secret().map(Some).map_err(reason)
    }

    fn store(&self, key: &[u8; 32]) -> Result<(), String> {
        let service = self.connect()?;
        // The default collection only: the session's own ends with the session, and the key with it.
        let collection = service.get_default_collection().map_err(reason)?;
        if collection.is_locked().map_err(reason)? {
            let _ = self.news.send(News::Unlocking);
            collection.unlock().map_err(reason)?;
        }
        collection
            .create_item(LABEL, HashMap::from(ATTRIBUTES), key, true, "application/octet-stream")
            .map(|_| ())
            .map_err(reason)
    }
}

/// Why, in words for Settings and the log.
fn reason(error: Error) -> String {
    match error {
        Error::Unavailable => "no keyring is running".into(),
        Error::Locked => "the keyring is locked".into(),
        Error::Prompt => "the keyring was not unlocked".into(),
        Error::NoResult => "the keyring has no default collection".into(),
        other => format!("the keyring failed: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Fake {
        holds: RefCell<Option<Vec<u8>>>,
        refuses: bool,
        forgets: bool,
    }

    impl Keyring for Fake {
        fn find(&self) -> Result<Option<Vec<u8>>, String> {
            Ok(self.holds.borrow().clone())
        }

        fn store(&self, key: &[u8; 32]) -> Result<(), String> {
            if self.refuses {
                return Err("refused".into());
            }
            if !self.forgets {
                *self.holds.borrow_mut() = Some(key.to_vec());
            }
            Ok(())
        }
    }

    #[test]
    fn the_key_is_made_once_and_found_again() {
        let keyring = Fake::default();
        let key = key_from(&keyring).expect("a key");
        assert_ne!(key, [0; 32]);
        assert_eq!(key_from(&keyring), Ok(key));
        assert_ne!(key_from(&Fake::default()), Ok(key), "each keyring has its own");
    }

    #[test]
    fn without_a_kept_key_there_is_none() {
        assert_eq!(key_from(&Fake { refuses: true, ..Fake::default() }), Err("refused".into()));
        assert!(key_from(&Fake { forgets: true, ..Fake::default() }).is_err());
    }

    #[test]
    fn a_key_that_is_not_ours_is_left_alone() {
        let keyring = Fake { holds: RefCell::new(Some(vec![1; 31])), ..Fake::default() };
        assert!(key_from(&keyring).is_err());
        assert_eq!(keyring.holds.borrow().as_deref(), Some(&[1; 31][..]));
    }

    /// With a keyring on the session bus whose default collection is unlocked:
    /// `cargo test -p hiwave-profile -- --ignored a_running_keyring_keeps_the_key`.
    #[test]
    #[ignore = "needs a running keyring, and leaves the key in it"]
    fn a_running_keyring_keeps_the_key() {
        let key = SecretServiceKey.key().expect("a key");
        assert_eq!(SecretServiceKey.key(), Ok(key));
    }
}
