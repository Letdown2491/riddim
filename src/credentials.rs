//! Keychain storage for riddim's secrets: the Spotify OAuth token and the
//! Soloist API key.
//!
//! Every secret is one account under [`SERVICE`]. The app ID gained its
//! capital once, so a secret can still sit under [`LEGACY_SERVICE`]. A read
//! moves it to the current name and deletes the old copy. A delete clears
//! both names. Before this, a delete removed only the current copy, and the
//! next read adopted the legacy one again, which undid sign-out.
//!
//! The functions here block on the platform keychain. Run them through
//! [`crate::credential_worker`].

use anyhow::{Context as _, Result, anyhow};

const SERVICE: &str = "io.github.Letdown2491.riddim";
/// The service name before the app ID gained its capital.
const LEGACY_SERVICE: &str = "io.github.letdown2491.riddim";
/// Written in place of a secret the keychain refused to delete, so it still
/// reads as absent.
const CLEARED: &str = "riddim-logged-out";

/// One stored secret, named by its keychain account.
#[derive(Clone, Copy)]
pub(crate) struct Credential {
    account: &'static str,
}

pub(crate) const OAUTH_TOKEN: Credential = Credential {
    account: "oauth-token",
};
pub(crate) const SOLOIST_API_KEY: Credential = Credential {
    account: "soloist-api-key",
};

impl Credential {
    pub(crate) fn load(self) -> Result<Option<String>> {
        load(&Keychain, self.account)
    }

    pub(crate) fn save(self, secret: &str) -> Result<()> {
        Keychain.set(SERVICE, self.account, secret)
    }

    pub(crate) fn delete(self) -> Result<()> {
        delete(&Keychain, self.account)
    }
}

/// What one keychain slot holds.
#[derive(Debug, PartialEq, Eq)]
enum Slot {
    Missing,
    /// Deliberately emptied: absent, and it must not fall back to the legacy
    /// name.
    Cleared,
    Secret(String),
}

/// The keychain operations the migration logic needs. Tests swap in an
/// in-memory store.
trait Store {
    fn get(&self, service: &str, account: &str) -> Result<Slot>;
    fn set(&self, service: &str, account: &str, secret: &str) -> Result<()>;
    /// Deletes the slot. A slot that is already missing counts as deleted.
    fn remove(&self, service: &str, account: &str) -> Result<()>;
}

fn load(store: &impl Store, account: &str) -> Result<Option<String>> {
    match store.get(SERVICE, account)? {
        Slot::Secret(secret) => return Ok(Some(secret)),
        Slot::Cleared => return Ok(None),
        Slot::Missing => {}
    }
    let Slot::Secret(secret) = store.get(LEGACY_SERVICE, account)? else {
        return Ok(None);
    };
    store.set(SERVICE, account, &secret)?;
    if let Err(error) = clear(store, LEGACY_SERVICE, account) {
        log::warn!("credentials: could not remove the legacy copy of {account}: {error:#}");
    }
    log::info!("credentials: moved {account} from the previous service name");
    Ok(Some(secret))
}

fn delete(store: &impl Store, account: &str) -> Result<()> {
    // Clear the legacy name first. If the current name were cleared and
    // the legacy one not, the next load would bring the secret back.
    clear(store, LEGACY_SERVICE, account)?;
    clear(store, SERVICE, account)
}

/// Removes a slot. If the keychain refuses, overwrite it with the cleared
/// marker so it still reads as absent.
fn clear(store: &impl Store, service: &str, account: &str) -> Result<()> {
    match store.remove(service, account) {
        Ok(()) => Ok(()),
        Err(remove_error) => store
            .set(service, account, CLEARED)
            .with_context(|| format!("could not clear {account} after {remove_error:#}")),
    }
}

struct Keychain;

impl Store for Keychain {
    fn get(&self, service: &str, account: &str) -> Result<Slot> {
        match keyring::Entry::new(service, account)?.get_password() {
            Ok(secret) if secret.is_empty() || secret == CLEARED => Ok(Slot::Cleared),
            Ok(secret) => Ok(Slot::Secret(secret)),
            Err(keyring::Error::NoEntry) => Ok(Slot::Missing),
            Err(error) => Err(anyhow!(error)),
        }
    }

    fn set(&self, service: &str, account: &str, secret: &str) -> Result<()> {
        keyring::Entry::new(service, account)?
            .set_password(secret)
            .map_err(Into::into)
    }

    fn remove(&self, service: &str, account: &str) -> Result<()> {
        match keyring::Entry::new(service, account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(anyhow!(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::HashMap};

    use super::*;

    #[derive(Default)]
    struct Memory {
        slots: RefCell<HashMap<(String, String), String>>,
        refuse_removal: bool,
    }

    impl Memory {
        fn put(&self, service: &str, account: &str, secret: &str) {
            self.slots
                .borrow_mut()
                .insert((service.to_owned(), account.to_owned()), secret.to_owned());
        }
    }

    impl Store for Memory {
        fn get(&self, service: &str, account: &str) -> Result<Slot> {
            Ok(
                match self
                    .slots
                    .borrow()
                    .get(&(service.to_owned(), account.to_owned()))
                {
                    None => Slot::Missing,
                    Some(secret) if secret == CLEARED => Slot::Cleared,
                    Some(secret) => Slot::Secret(secret.clone()),
                },
            )
        }

        fn set(&self, service: &str, account: &str, secret: &str) -> Result<()> {
            self.put(service, account, secret);
            Ok(())
        }

        fn remove(&self, service: &str, account: &str) -> Result<()> {
            if self.refuse_removal {
                return Err(anyhow!("keychain refused"));
            }
            self.slots
                .borrow_mut()
                .remove(&(service.to_owned(), account.to_owned()));
            Ok(())
        }
    }

    #[test]
    fn load_moves_a_legacy_secret_and_drops_the_old_copy() {
        let store = Memory::default();
        store.put(LEGACY_SERVICE, "token", "secret");

        assert_eq!(load(&store, "token").unwrap().as_deref(), Some("secret"));
        assert_eq!(
            store.get(SERVICE, "token").unwrap(),
            Slot::Secret("secret".into())
        );
        assert_eq!(store.get(LEGACY_SERVICE, "token").unwrap(), Slot::Missing);
    }

    #[test]
    fn delete_after_migration_stays_deleted() {
        let store = Memory::default();
        store.put(LEGACY_SERVICE, "token", "secret");
        load(&store, "token").unwrap();

        delete(&store, "token").unwrap();

        assert_eq!(load(&store, "token").unwrap(), None);
    }

    #[test]
    fn delete_clears_a_legacy_copy_that_was_never_migrated() {
        let store = Memory::default();
        store.put(SERVICE, "token", "current");
        store.put(LEGACY_SERVICE, "token", "stale");

        delete(&store, "token").unwrap();

        assert_eq!(load(&store, "token").unwrap(), None);
    }

    #[test]
    fn a_refused_delete_still_reads_as_absent() {
        let store = Memory {
            refuse_removal: true,
            ..Memory::default()
        };
        store.put(SERVICE, "token", "current");
        store.put(LEGACY_SERVICE, "token", "stale");

        delete(&store, "token").unwrap();

        assert_eq!(load(&store, "token").unwrap(), None);
    }
}
