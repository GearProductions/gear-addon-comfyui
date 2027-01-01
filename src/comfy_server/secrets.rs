//! The Hugging Face token, kept in the system's keychain (Windows Credential Manager, the macOS
//! Keychain, the kernel keyring on Linux) under the add-on's entry.

// The keychain entries' service.
#[cfg(not(test))]
const SERVICE: &str = "gear.comfyui";
const USER: &str = "huggingface";

fn store(user: &str, token: &str) -> Result<(), String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("The token is empty".into());
    }
    sys::write(user, token)
}

pub fn hf_token() -> Option<String> {
    sys::read(USER).ok().flatten()
}

pub fn store_hf_token(token: &str) -> Result<(), String> {
    store(USER, token)
}

pub fn forget_hf_token() -> Result<(), String> {
    sys::delete(USER)
}

/// Can this system keep a secret?
pub fn keychain_available() -> bool {
    sys::available()
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod sys {
    #[cfg(not(test))]
    use super::SERVICE;
    use keyring::{Entry, Error};

    #[cfg(test)]
    fn entry(_: &str) -> Result<&'static Entry, String> {
        static MOCK: std::sync::OnceLock<Entry> = std::sync::OnceLock::new();
        Ok(MOCK.get_or_init(|| Entry::new_with_credential(Box::new(keyring::mock::MockCredential::default()))))
    }
    #[cfg(not(test))]
    fn entry(user: &str) -> Result<Entry, String> {
        Entry::new(SERVICE, user).map_err(|e| format!("The system's keychain is not available ({e})"))
    }

    pub fn read(user: &str) -> Result<Option<String>, String> {
        match entry(user)?.get_password() {
            Ok(p) => Ok(Some(p)),
            Err(Error::NoEntry) => Ok(None),
            Err(e) => Err(format!("The system's keychain could not be read ({e})")),
        }
    }

    pub fn write(user: &str, value: &str) -> Result<(), String> {
        entry(user)?
            .set_password(value)
            .map_err(|_| "The system keychain refused the token".to_string())
    }

    pub fn delete(user: &str) -> Result<(), String> {
        match entry(user)?.delete_credential() {
            Ok(()) | Err(Error::NoEntry) => Ok(()),
            Err(e) => Err(format!("The system's keychain could not forget the token ({e})")),
        }
    }

    pub fn available() -> bool {
        matches!(entry("probe").map(|e| e.get_password()), Ok(Ok(_)) | Ok(Err(Error::NoEntry)))
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod sys {
    const NONE: &str = "This system has no keychain the add-on can use";

    pub fn read(_user: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    pub fn write(_user: &str, _value: &str) -> Result<(), String> {
        Err(NONE.into())
    }

    pub fn delete(_user: &str) -> Result<(), String> {
        Ok(())
    }

    pub fn available() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Store, read back, forget, under a test-only entry; a keychain that refuses (a session
    /// without one) skips the test rather than failing it.
    #[test]
    fn store_read_forget() {
        let user = "huggingface-test";
        if let Err(e) = sys::write(user, "hf_test_value_123") {
            eprintln!("keychain unavailable here: {e}: skipped");
            assert!(!keychain_available() || cfg!(target_os = "linux"));
            return;
        }
        assert!(keychain_available());
        assert_eq!(sys::read(user).unwrap().as_deref(), Some("hf_test_value_123"));
        sys::write(user, "hf_second").unwrap();
        assert_eq!(sys::read(user).unwrap().as_deref(), Some("hf_second"));
        sys::delete(user).unwrap();
        assert_eq!(sys::read(user).unwrap(), None);
        sys::delete(user).unwrap();
        assert!(store_hf_token("   ").is_err() && store_hf_token("").is_err());
    }
}
