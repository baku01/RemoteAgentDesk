//! Keeping the OpenAI key, against a fake credential store: the real one is never touched.

use std::collections::HashMap;
use std::sync::Mutex;

use rcd_core::agent::secrets::{self, Secret, SystemVault, Vault, VaultError, OPENAI_KEY};

const KEY: &str = "sk-proj-SECRETSECRETSECRET-WXYZ";
const OTHER: &str = "sk-proj-ANOTHERANOTHERANOTHER-1234";

#[derive(Default)]
struct FakeVault {
    entries: Mutex<HashMap<String, Secret>>,
    failure: Option<VaultError>,
    /// Says it saved, and did not.
    forgets: bool,
}

impl FakeVault {
    fn check(&self) -> Result<(), VaultError> {
        self.failure.map_or(Ok(()), Err)
    }
}

impl Vault for FakeVault {
    fn read(&self, entry: &str) -> Result<Option<Secret>, VaultError> {
        self.check()?;
        Ok(self.entries.lock().unwrap().get(entry).cloned())
    }

    fn write(&self, entry: &str, secret: &Secret) -> Result<(), VaultError> {
        self.check()?;
        if !self.forgets {
            self.entries.lock().unwrap().insert(entry.into(), secret.clone());
        }
        Ok(())
    }

    fn remove(&self, entry: &str) -> Result<(), VaultError> {
        self.check()?;
        self.entries.lock().unwrap().remove(entry);
        Ok(())
    }
}

#[test]
fn a_key_is_saved_replaced_read_and_removed() {
    let vault = FakeVault::default();
    assert_eq!(vault.read(OPENAI_KEY), Ok(None));
    let saved = secrets::save(&vault, OPENAI_KEY, &format!("  {KEY}\n")).unwrap();
    assert_eq!(saved.expose(), KEY);
    assert_eq!(vault.read(OPENAI_KEY), Ok(Some(saved)));

    secrets::save(&vault, OPENAI_KEY, OTHER).unwrap();
    assert_eq!(vault.read(OPENAI_KEY).unwrap().unwrap().expose(), OTHER);
    assert_eq!(vault.entries.lock().unwrap().len(), 1);

    vault.remove(OPENAI_KEY).unwrap();
    vault.remove(OPENAI_KEY).unwrap();
    assert_eq!(vault.read(OPENAI_KEY), Ok(None));
}

#[test]
fn what_cannot_be_a_key_does_not_replace_the_saved_one() {
    let vault = FakeVault::default();
    secrets::save(&vault, OPENAI_KEY, KEY).unwrap();
    for text in ["", "  \n", "sk proj", "sk-\nproj", "chavé", &"k".repeat(2561)] {
        assert_eq!(secrets::save(&vault, OPENAI_KEY, text), Err(VaultError::InvalidKey), "{text:?}");
    }
    assert_eq!(vault.read(OPENAI_KEY).unwrap().unwrap().expose(), KEY);
}

#[test]
fn a_store_that_fails_is_an_error_and_never_a_saved_key() {
    for failure in [VaultError::Unavailable(-25291), VaultError::Denied(-128), VaultError::Unreadable] {
        let vault = FakeVault {
            failure: Some(failure),
            ..Default::default()
        };
        assert_eq!(secrets::save(&vault, OPENAI_KEY, KEY), Err(failure));
        assert_eq!(vault.read(OPENAI_KEY), Err(failure));
        assert_eq!(vault.remove(OPENAI_KEY), Err(failure));
        assert!(vault.entries.lock().unwrap().is_empty());
    }
    let vault = FakeVault {
        forgets: true,
        ..Default::default()
    };
    assert_eq!(secrets::save(&vault, OPENAI_KEY, KEY), Err(VaultError::Unreadable));
}

#[test]
fn the_key_is_never_shown() {
    let secret = Secret::new(KEY).unwrap();
    assert_eq!(secret.hint(), "…WXYZ");
    assert_eq!(format!("{secret:?}"), "Secret(…WXYZ)");
    assert_eq!(Secret::new("sk-short").unwrap().hint(), "…");

    let invalid = Secret::new(&format!("{KEY} {KEY}")).unwrap_err();
    for error in [invalid, VaultError::Denied(5), VaultError::Unavailable(1), VaultError::Unreadable] {
        let shown = format!("{error} {error:?} {:?}", anyhow::Error::new(error).context("salvando a chave"));
        assert!(!shown.contains("SECRET") && !shown.contains("WXYZ"), "{shown}");
    }
    let unavailable = VaultError::Unavailable(1312).to_string();
    assert!(unavailable.contains("não está disponível (código 1312)"), "{unavailable}");
}

#[test]
fn the_system_store_takes_the_place_of_the_fake() {
    // Only that it fits: calling it would reach this machine's real store.
    let _: &dyn Vault = &SystemVault;
}
