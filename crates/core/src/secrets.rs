//! Connection passwords live in the system keyring (the Secret Service, or the secret portal inside a Flatpak), never
//! in settings.toml. Every call blocks on D-Bus, so call these from a worker thread, never from the UI thread.
use std::collections::HashMap;

use futures_lite::future::block_on;

/// What identifies one connection's password in the keyring.
fn attributes(id: &str) -> HashMap<&str, &str> {
    HashMap::from([("application", "fastdb"), ("connection", id)])
}

/// `Ok(None)`: nothing saved. `Err`: the keyring itself could not be reached (locked, not running).
pub fn get(id: &str) -> Result<Option<String>, String> {
    block_on(async {
        let keyring = oo7::Keyring::new().await.map_err(|e| e.to_string())?;
        let items = keyring.search_items(&attributes(id)).await.map_err(|e| e.to_string())?;
        let Some(item) = items.first() else { return Ok(None) };
        let secret = item.secret().await.map_err(|e| e.to_string())?;
        Ok(Some(String::from_utf8_lossy(&secret).into_owned()))
    })
}

pub fn set(id: &str, label: &str, password: &str) -> Result<(), String> {
    block_on(async {
        let keyring = oo7::Keyring::new().await.map_err(|e| e.to_string())?;
        keyring
            .create_item(&format!("FastDB: {label}"), &attributes(id), password, true)
            .await
            .map_err(|e| e.to_string())
    })
}

pub fn delete(id: &str) -> Result<(), String> {
    block_on(async {
        let keyring = oo7::Keyring::new().await.map_err(|e| e.to_string())?;
        keyring.delete(&attributes(id)).await.map_err(|e| e.to_string())
    })
}

#[cfg(test)]
mod tests {
    /// Needs a running keyring and may ask to unlock it, so it only runs on request:
    /// `cargo test -p fastdb-core -- --ignored keyring`.
    #[test]
    #[ignore]
    fn keyring_round_trip() {
        let id = format!("test-{}", std::process::id());
        super::set(&id, "test", "s3cret").unwrap();
        assert_eq!(super::get(&id).unwrap().as_deref(), Some("s3cret"));
        super::delete(&id).unwrap();
        assert_eq!(super::get(&id).unwrap(), None);
    }
}
