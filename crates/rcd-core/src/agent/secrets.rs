//! API keys in the system's credential store: Keychain on macOS, Credential Manager on Windows.
//! There is no other place for them: when the store is unavailable, a key can only be used until
//! the app closes. The Anthropic key is not here, it stays in `claude.json` (`ClaudeSettings`).
//!
//! The calls can wait for the user (macOS may ask for the password): not for the UI thread.

use std::fmt;

/// The OpenAI key's entry.
pub const OPENAI_KEY: &str = "openai-api-key";

#[cfg(any(target_os = "macos", windows))]
const SERVICE: &str = "RemoteAgentDesk";
/// What Credential Manager takes (`CRED_MAX_CREDENTIAL_BLOB_SIZE`).
const MAX_BYTES: usize = 2560;

/// A key. It never shows itself: `Debug` and `hint` give its last characters at most, and it
/// has no `Display` or `Serialize`.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// What the user typed or pasted, without the spaces around it.
    pub fn new(text: &str) -> Result<Self, VaultError> {
        let text = text.trim();
        // It goes in an HTTP header.
        if text.is_empty() || text.len() > MAX_BYTES || !text.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(VaultError::InvalidKey);
        }
        Ok(Self(text.into()))
    }

    /// The key itself, for the request that needs it and nothing else.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// `…WXYZ`, to show which key is saved. A short one is not shown at all.
    pub fn hint(&self) -> String {
        match self.0.len() {
            0..12 => "…".into(),
            len => format!("…{}", &self.0[len - 4..]),
        }
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secret({})", self.hint())
    }
}

/// Never has the key, only the system's code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultError {
    /// What was typed cannot be a key.
    InvalidKey,
    /// The user or the system refused access.
    Denied(i32),
    /// There is no store, it is locked, or it failed.
    Unavailable(i32),
    /// The store has something else under this entry, or did not keep what was saved.
    Unreadable,
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let store = if cfg!(windows) {
            "o Gerenciador de Credenciais do Windows"
        } else {
            "o app Chaves do macOS"
        };
        match self {
            Self::InvalidKey => write!(f, "isto não parece uma chave de API: confira se foi copiada inteira, sem espaços"),
            Self::Denied(code) => write!(f, "{store} negou o acesso à chave (código {code})"),
            Self::Unavailable(code) => write!(
                f,
                "{store} não está disponível (código {code}). A chave não é guardada em nenhum outro lugar"
            ),
            Self::Unreadable => write!(f, "{store} não devolveu uma chave válida: salve a chave de novo"),
        }
    }
}

impl std::error::Error for VaultError {}

/// Where keys are kept, by entry. `SystemVault`, or a fake in tests.
pub trait Vault: Send + Sync {
    /// `None` when nothing was saved.
    fn read(&self, entry: &str) -> Result<Option<Secret>, VaultError>;
    /// Replaces what was there.
    fn write(&self, entry: &str, secret: &Secret) -> Result<(), VaultError>;
    /// Fine when there is nothing to remove.
    fn remove(&self, entry: &str) -> Result<(), VaultError>;
}

/// Saves what the user typed in place of the previous key, and reads it back: `Ok` means it is
/// really there.
pub fn save(vault: &dyn Vault, entry: &str, text: &str) -> Result<Secret, VaultError> {
    let secret = Secret::new(text)?;
    vault.write(entry, &secret)?;
    match vault.read(entry)? {
        Some(saved) if saved == secret => Ok(secret),
        _ => Err(VaultError::Unreadable),
    }
}

/// The OpenAI key as the app has it: from the store or, when the store fails, only here until
/// the app closes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenAiKey {
    key: Option<Secret>,
    /// Why the store could not be used, the last time.
    failure: Option<VaultError>,
}

/// Where the key in use comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    Vault,
    /// Only this run of the app has it.
    Memory,
    /// `OPENAI_API_KEY`.
    Environment,
}

impl OpenAiKey {
    pub fn read(vault: &dyn Vault) -> Self {
        match vault.read(OPENAI_KEY) {
            Ok(key) => Self { key, failure: None },
            Err(e) => Self {
                key: None,
                failure: Some(e),
            },
        }
    }

    /// What the user typed, from now on. When the store fails it is kept here (see `failure`);
    /// the only error is a text that cannot be a key.
    pub fn save(vault: &dyn Vault, text: &str) -> Result<Self, VaultError> {
        let key = Some(Secret::new(text)?);
        let failure = save(vault, OPENAI_KEY, text).err();
        Ok(Self { key, failure })
    }

    /// Out of the store and of the app. After a `failure` it may still be in the store.
    pub fn remove(vault: &dyn Vault) -> Self {
        Self {
            key: None,
            failure: vault.remove(OPENAI_KEY).err(),
        }
    }

    pub fn failure(&self) -> Option<VaultError> {
        self.failure
    }

    /// There is no key here, but the store may have one by now: it was locked, or refused.
    pub fn is_missing(&self) -> bool {
        self.key.is_none()
    }

    /// The key to use and where it comes from. `OPENAI_API_KEY` is for when there is no other.
    pub fn in_use(&self) -> Result<Option<(Secret, KeySource)>, VaultError> {
        self.resolve(|name| std::env::var(name).ok())
    }

    pub(super) fn resolve(&self, var: impl Fn(&str) -> Option<String>) -> Result<Option<(Secret, KeySource)>, VaultError> {
        if let Some(key) = &self.key {
            let source = match self.failure {
                Some(_) => KeySource::Memory,
                None => KeySource::Vault,
            };
            return Ok(Some((key.clone(), source)));
        }
        match (var("OPENAI_API_KEY").filter(|v| !v.trim().is_empty()), self.failure) {
            (Some(key), _) => Secret::new(&key).map(|key| Some((key, KeySource::Environment))),
            (None, Some(failure)) => Err(failure),
            (None, None) => Ok(None),
        }
    }
}

/// This user's credential store on this machine.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemVault;

impl Vault for SystemVault {
    fn read(&self, entry: &str) -> Result<Option<Secret>, VaultError> {
        system::read(entry)
    }

    fn write(&self, entry: &str, secret: &Secret) -> Result<(), VaultError> {
        system::write(entry, secret)
    }

    fn remove(&self, entry: &str) -> Result<(), VaultError> {
        system::remove(entry)
    }
}

#[cfg(any(target_os = "macos", windows))]
fn stored(bytes: &[u8]) -> Result<Secret, VaultError> {
    let text = std::str::from_utf8(bytes).map_err(|_| VaultError::Unreadable)?;
    Secret::new(text).map_err(|_| VaultError::Unreadable)
}

/// A generic password in the login keychain, which does not go to iCloud.
#[cfg(target_os = "macos")]
mod system {
    use core_foundation::base::{CFType, CFTypeRef, TCFType as _};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::data::CFData;
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::string::{CFString, CFStringRef};

    use super::{stored, Secret, VaultError, SERVICE};

    const NOT_FOUND: i32 = -25300;
    const USER_CANCELED: i32 = -128;
    const AUTH_FAILED: i32 = -25293;

    #[link(name = "Security", kind = "framework")]
    extern "C" {
        static kSecClass: CFStringRef;
        static kSecClassGenericPassword: CFStringRef;
        static kSecAttrService: CFStringRef;
        static kSecAttrAccount: CFStringRef;
        static kSecReturnData: CFStringRef;
        static kSecValueData: CFStringRef;

        fn SecItemAdd(attributes: CFDictionaryRef, result: *mut CFTypeRef) -> i32;
        fn SecItemCopyMatching(query: CFDictionaryRef, result: *mut CFTypeRef) -> i32;
        fn SecItemUpdate(query: CFDictionaryRef, changes: CFDictionaryRef) -> i32;
        fn SecItemDelete(query: CFDictionaryRef) -> i32;
    }

    type Pair = (CFString, CFType);

    fn pair(key: CFStringRef, value: CFType) -> Pair {
        // The framework's own constants, which are never freed.
        (unsafe { CFString::wrap_under_get_rule(key) }, value)
    }

    fn item(entry: &str) -> Vec<Pair> {
        unsafe {
            vec![
                pair(kSecClass, CFString::wrap_under_get_rule(kSecClassGenericPassword).as_CFType()),
                pair(kSecAttrService, CFString::new(SERVICE).as_CFType()),
                pair(kSecAttrAccount, CFString::new(entry).as_CFType()),
            ]
        }
    }

    fn done(status: i32) -> Result<(), VaultError> {
        match status {
            0 => Ok(()),
            USER_CANCELED | AUTH_FAILED => Err(VaultError::Denied(status)),
            _ => Err(VaultError::Unavailable(status)),
        }
    }

    pub fn read(entry: &str) -> Result<Option<Secret>, VaultError> {
        let mut query = item(entry);
        query.push(pair(unsafe { kSecReturnData }, CFBoolean::true_value().as_CFType()));
        let query = CFDictionary::from_CFType_pairs(&query);
        let mut found: CFTypeRef = std::ptr::null();
        let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut found) };
        if status == NOT_FOUND {
            return Ok(None);
        }
        done(status)?;
        if found.is_null() {
            return Err(VaultError::Unreadable);
        }
        // `kSecReturnData` alone makes the result the data, which is ours to release.
        let data = unsafe { CFData::wrap_under_create_rule(found.cast()) };
        stored(data.bytes()).map(Some)
    }

    pub fn write(entry: &str, secret: &Secret) -> Result<(), VaultError> {
        let data = CFData::from_buffer(secret.expose().as_bytes());
        let data = pair(unsafe { kSecValueData }, data.as_CFType());
        let mut attributes = item(entry);
        let query = CFDictionary::from_CFType_pairs(&attributes);
        let changes = CFDictionary::from_CFType_pairs(std::slice::from_ref(&data));
        let status = unsafe { SecItemUpdate(query.as_concrete_TypeRef(), changes.as_concrete_TypeRef()) };
        if status != NOT_FOUND {
            return done(status);
        }
        attributes.push(data);
        let new = CFDictionary::from_CFType_pairs(&attributes);
        done(unsafe { SecItemAdd(new.as_concrete_TypeRef(), std::ptr::null_mut()) })
    }

    pub fn remove(entry: &str) -> Result<(), VaultError> {
        let query = CFDictionary::from_CFType_pairs(&item(entry));
        match unsafe { SecItemDelete(query.as_concrete_TypeRef()) } {
            NOT_FOUND => Ok(()),
            status => done(status),
        }
    }
}

/// A generic credential of this user on this machine, which does not roam.
#[cfg(windows)]
mod system {
    use windows::core::{Error, PCWSTR, PWSTR};
    use windows::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
    };

    use super::{stored, Secret, VaultError, SERVICE};

    const ACCESS_DENIED: i32 = 5;
    const NOT_FOUND: i32 = 1168;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn target(entry: &str) -> Vec<u16> {
        wide(&format!("{SERVICE}/{entry}"))
    }

    /// `None` when there is no such credential.
    fn failure(error: &Error) -> Option<VaultError> {
        // The Win32 code in the HRESULT.
        match error.code().0 & 0xFFFF {
            NOT_FOUND => None,
            ACCESS_DENIED => Some(VaultError::Denied(ACCESS_DENIED)),
            code => Some(VaultError::Unavailable(code)),
        }
    }

    pub fn read(entry: &str) -> Result<Option<Secret>, VaultError> {
        let target = target(entry);
        let mut found: *mut CREDENTIALW = std::ptr::null_mut();
        if let Err(e) = unsafe { CredReadW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None, &mut found) } {
            return failure(&e).map_or(Ok(None), Err);
        }
        // On success `found` is a credential of the system's, valid until `CredFree`.
        let secret = unsafe {
            let (blob, size) = ((*found).CredentialBlob, (*found).CredentialBlobSize as usize);
            let secret = if blob.is_null() {
                Err(VaultError::Unreadable)
            } else {
                stored(std::slice::from_raw_parts(blob, size))
            };
            CredFree(found.cast_const().cast());
            secret
        };
        secret.map(Some)
    }

    pub fn write(entry: &str, secret: &Secret) -> Result<(), VaultError> {
        let mut target = target(entry);
        let mut user = wide(entry);
        let mut blob = secret.expose().as_bytes().to_vec();
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target.as_mut_ptr()),
            // At most `MAX_BYTES`.
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: PWSTR(user.as_mut_ptr()),
            ..Default::default()
        };
        // 1168 is not an answer to a write, but it would not be a success either.
        unsafe { CredWriteW(&credential, 0) }.map_err(|e| failure(&e).unwrap_or(VaultError::Unavailable(NOT_FOUND)))
    }

    pub fn remove(entry: &str) -> Result<(), VaultError> {
        let target = target(entry);
        match unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None) } {
            Err(e) => failure(&e).map_or(Ok(()), Err),
            Ok(()) => Ok(()),
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod system {
    use super::{Secret, VaultError};

    pub fn read(_entry: &str) -> Result<Option<Secret>, VaultError> {
        Err(VaultError::Unavailable(0))
    }

    pub fn write(_entry: &str, _secret: &Secret) -> Result<(), VaultError> {
        Err(VaultError::Unavailable(0))
    }

    pub fn remove(_entry: &str) -> Result<(), VaultError> {
        Err(VaultError::Unavailable(0))
    }
}
