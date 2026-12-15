use crate::model::{normalize_publish_url, Destination, Secret};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::rngs::SysRng;
use rand::TryRng;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tokio::sync::broadcast;

const VERSION: u32 = 1;
const MASTER_FILE: &str = "master.key";
const DEST_FILE: &str = "destinations.json";

/// Saved destinations. Stream keys are encrypted with XChaCha20-Poly1305.
///
/// The dashboard calls [`list`](Self::list), [`add`](Self::add),
/// [`remove`](Self::remove), [`set_enabled`](Self::set_enabled), and
/// [`set_key`](Self::set_key). Each change is on disk before it returns,
/// and the running relay applies it without restarting ingest.
pub struct Store {
    dest_path: PathBuf,
    master: [u8; 32],
    inner: Mutex<State>,
    changes: broadcast::Sender<()>,
}

#[derive(Clone)]
struct State {
    next_id: u64,
    destinations: Vec<Destination>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskFile {
    version: u32,
    next_id: u64,
    destinations: Vec<DiskDest>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskDest {
    id: u64,
    name: String,
    url: String,
    enabled: bool,
    nonce: String,
    ciphertext: String,
}

/// Per-OS user data directory, joined with `streambot`.
pub fn default_data_dir() -> Result<PathBuf, String> {
    let base = dirs::data_dir()
        .ok_or("could not find a user data directory; pass --data-dir or set STREAMBOT_DATA_DIR")?;
    Ok(base.join("streambot"))
}

impl Store {
    /// Open `dir`, creating it and the master key on first use.
    ///
    /// A destinations file that does not decrypt is an error. Nothing is dropped.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, String> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir)
            .map_err(|err| format!("create data dir {}: {err}", dir.display()))?;
        let key_path = dir.join(MASTER_FILE);
        let dest_path = dir.join(DEST_FILE);
        let master = load_master(&key_path, dest_path.is_file())?;
        let state = if dest_path.is_file() {
            load_destinations(&master, &dest_path)?
        } else {
            State {
                next_id: 1,
                destinations: Vec::new(),
            }
        };
        let (changes, _) = broadcast::channel(32);
        Ok(Self {
            dest_path,
            master,
            inner: Mutex::new(state),
            changes,
        })
    }

    pub fn list(&self) -> Result<Vec<Destination>, String> {
        Ok(self.lock()?.destinations.clone())
    }

    /// `url` is `rtmp://host[:port]/app` with no stream key. The key is stored encrypted.
    pub fn add(&self, name: &str, url: &str, key: Secret) -> Result<Destination, String> {
        let name = clean_name(name)?;
        let url = normalize_publish_url(url)?;
        if key.expose().is_empty() {
            return Err("stream key is empty".into());
        }
        self.update(move |state| {
            if state.next_id == u64::MAX {
                return Err("destination id space exhausted".into());
            }
            let id = state.next_id;
            state.next_id += 1;
            let dest = Destination {
                id,
                name,
                url,
                key,
                enabled: true,
            };
            state.destinations.push(dest.clone());
            Ok(Some(dest))
        })?
        .ok_or_else(|| "destination was not saved".to_string())
    }

    pub fn remove(&self, id: u64) -> Result<(), String> {
        self.update(|state| {
            let index = state
                .destinations
                .iter()
                .position(|dest| dest.id == id)
                .ok_or_else(|| format!("unknown destination {id}"))?;
            state.destinations.remove(index);
            Ok(Some(()))
        })?;
        Ok(())
    }

    pub fn set_enabled(&self, id: u64, enabled: bool) -> Result<(), String> {
        self.update(|state| {
            let dest = state
                .destinations
                .iter_mut()
                .find(|dest| dest.id == id)
                .ok_or_else(|| format!("unknown destination {id}"))?;
            if dest.enabled == enabled {
                return Ok(None);
            }
            dest.enabled = enabled;
            Ok(Some(()))
        })?;
        Ok(())
    }

    pub fn set_key(&self, id: u64, key: Secret) -> Result<(), String> {
        if key.expose().is_empty() {
            return Err("stream key is empty".into());
        }
        self.update(move |state| {
            let dest = state
                .destinations
                .iter_mut()
                .find(|dest| dest.id == id)
                .ok_or_else(|| format!("unknown destination {id}"))?;
            if dest.key == key {
                return Ok(None);
            }
            dest.key = key;
            Ok(Some(()))
        })?;
        Ok(())
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changes.subscribe()
    }

    fn update<T>(
        &self,
        change: impl FnOnce(&mut State) -> Result<Option<T>, String>,
    ) -> Result<Option<T>, String> {
        let mut guard = self.lock()?;
        let mut next = guard.clone();
        let Some(value) = change(&mut next)? else {
            return Ok(None);
        };
        write_destinations(&self.master, &self.dest_path, &next)?;
        *guard = next;
        drop(guard);
        let _ = self.changes.send(());
        Ok(Some(value))
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, State>, String> {
        self.inner
            .lock()
            .map_err(|_| "destination store lock poisoned".to_string())
    }
}

fn clean_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("destination name is empty".into());
    }
    if name.chars().any(|ch| ch.is_control()) {
        return Err("destination name has control characters".into());
    }
    Ok(name.to_string())
}

fn load_master(path: &Path, dest_exists: bool) -> Result<[u8; 32], String> {
    if path.is_file() {
        return read_master(path);
    }
    if dest_exists {
        return Err(format!(
            "{MASTER_FILE} is missing but {DEST_FILE} exists; refusing to drop saved destinations"
        ));
    }
    create_master(path)
}

fn read_master(path: &Path) -> Result<[u8; 32], String> {
    let bytes = fs::read(path).map_err(|err| format!("read {}: {err}", path.display()))?;
    if bytes.len() != 32 {
        return Err(format!(
            "{} is {} bytes, expected 32; refusing to continue",
            path.display(),
            bytes.len()
        ));
    }
    owner_only(path)?;
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

fn create_master(path: &Path) -> Result<[u8; 32], String> {
    let key = random_bytes::<32>()?;
    match open_new_private(path) {
        Ok(mut file) => {
            file.write_all(&key)
                .map_err(|err| format!("write {}: {err}", path.display()))?;
            file.sync_all()
                .map_err(|err| format!("sync {}: {err}", path.display()))?;
            owner_only(path)?;
            sync_dir(path)?;
            Ok(key)
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => read_master(path),
        Err(err) => Err(format!("create {}: {err}", path.display())),
    }
}

fn load_destinations(master: &[u8; 32], path: &Path) -> Result<State, String> {
    let bytes = fs::read(path).map_err(|err| format!("read {}: {err}", path.display()))?;
    let file: DiskFile = serde_json::from_slice(&bytes)
        .map_err(|err| format!("{DEST_FILE} is not a valid destination store: {err}"))?;
    if file.version != VERSION {
        return Err(format!(
            "{DEST_FILE} version {} is not supported",
            file.version
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let mut destinations = Vec::with_capacity(file.destinations.len());
    for disk in &file.destinations {
        if disk.id == 0 || disk.id >= file.next_id || !seen.insert(disk.id) {
            return Err(format!(
                "{DEST_FILE} has a duplicate or out-of-range id {}; refusing to load",
                disk.id
            ));
        }
        destinations.push(Destination {
            id: disk.id,
            name: disk.name.clone(),
            url: disk.url.clone(),
            key: decrypt_key(master, disk)?,
            enabled: disk.enabled,
        });
    }
    Ok(State {
        next_id: file.next_id,
        destinations,
    })
}

fn write_destinations(master: &[u8; 32], path: &Path, state: &State) -> Result<(), String> {
    let mut destinations = Vec::with_capacity(state.destinations.len());
    for dest in &state.destinations {
        destinations.push(encrypt_dest(master, dest)?);
    }
    let file = DiskFile {
        version: VERSION,
        next_id: state.next_id,
        destinations,
    };
    let mut bytes =
        serde_json::to_vec_pretty(&file).map_err(|err| format!("encode {DEST_FILE}: {err}"))?;
    bytes.push(b'\n');
    atomic_write(path, &bytes)
}

fn encrypt_dest(master: &[u8; 32], dest: &Destination) -> Result<DiskDest, String> {
    let nonce_raw = random_bytes::<24>()?;
    let nonce = xnonce(&nonce_raw)?;
    let cipher = cipher(master)?;
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: dest.key.expose().as_bytes(),
                aad: &dest.id.to_le_bytes(),
            },
        )
        .map_err(|_| format!("destination {}: failed to encrypt the stream key", dest.id))?;
    Ok(DiskDest {
        id: dest.id,
        name: dest.name.clone(),
        url: dest.url.clone(),
        enabled: dest.enabled,
        nonce: STANDARD.encode(nonce_raw),
        ciphertext: STANDARD.encode(ciphertext),
    })
}

fn decrypt_key(master: &[u8; 32], disk: &DiskDest) -> Result<Secret, String> {
    let nonce_raw = STANDARD
        .decode(disk.nonce.trim())
        .map_err(|_| format!("destination {}: stream key nonce is not valid", disk.id))?;
    let ciphertext = STANDARD.decode(disk.ciphertext.trim()).map_err(|_| {
        format!(
            "destination {}: stream key ciphertext is not valid",
            disk.id
        )
    })?;
    let nonce = xnonce(&nonce_raw)
        .map_err(|_| format!("destination {}: stream key nonce is not 24 bytes", disk.id))?;
    let cipher = cipher(master)?;
    let plain = cipher
        .decrypt(
            &nonce,
            Payload {
                msg: &ciphertext,
                aad: &disk.id.to_le_bytes(),
            },
        )
        .map_err(|_| {
            format!(
                "destination {}: stream key failed authentication; the master key does not match or {DEST_FILE} was tampered",
                disk.id
            )
        })?;
    let text = String::from_utf8(plain)
        .map_err(|_| format!("destination {}: decrypted stream key is not utf-8", disk.id))?;
    Ok(Secret::new(text))
}

fn cipher(master: &[u8; 32]) -> Result<XChaCha20Poly1305, String> {
    XChaCha20Poly1305::new_from_slice(master).map_err(|_| "master key must be 32 bytes".to_string())
}

fn xnonce(bytes: &[u8]) -> Result<XNonce, String> {
    let array: [u8; 24] = bytes
        .try_into()
        .map_err(|_| "stream key nonce must be 24 bytes".to_string())?;
    Ok(array.into())
}

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut bytes = [0u8; N];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|err| format!("read system random: {err}"))?;
    Ok(bytes)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("store");
    let tmp = parent.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let write = (|| -> Result<(), String> {
        let mut file = open_truncate_private(&tmp)?;
        file.write_all(bytes)
            .map_err(|err| format!("write {}: {err}", tmp.display()))?;
        file.sync_all()
            .map_err(|err| format!("sync {}: {err}", tmp.display()))?;
        Ok(())
    })();
    if let Err(err) = write {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    #[cfg(windows)]
    if path.exists() {
        if let Err(err) = fs::remove_file(path) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("replace {}: {err}", path.display()));
        }
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("replace {}: {err}", path.display()));
    }
    owner_only(path)?;
    sync_dir(path)
}

fn open_new_private(path: &Path) -> std::io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn open_truncate_private(path: &Path) -> Result<fs::File, String> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .map_err(|err| format!("open {}: {err}", path.display()))
}

fn owner_only(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("set permissions on {}: {err}", path.display()))
    }
    #[cfg(not(unix))]
    {
        // Windows has no Unix mode bits; the key file inherits the creating user's ACL.
        let _ = path;
        Ok(())
    }
}

fn sync_dir(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    let dir = fs::File::open(parent).map_err(|err| format!("open {}: {err}", parent.display()))?;
    dir.sync_all()
        .map_err(|err| format!("sync {}: {err}", parent.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    fn scratch() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "streambot-store-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn contains_key(dir: &Path, key: &str) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("tmp") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            if bytes
                .windows(key.len())
                .any(|window| window == key.as_bytes())
            {
                return true;
            }
        }
        false
    }

    #[test]
    fn round_trip_keeps_keys_and_enabled_flag() {
        let dir = scratch();
        let first = "round-trip-key-abc123xyz-7781";
        let second = "round-trip-key-replaced-0091";
        {
            let store = Store::open(&dir).unwrap();
            let dest = store
                .add("twitch", "rtmp://live.example/app", Secret::new(first))
                .unwrap();
            assert_eq!(dest.id, 1);
            assert_eq!(dest.url, "rtmp://live.example:1935/app");
            assert!(dest.enabled);
            store.set_enabled(dest.id, false).unwrap();
            store.set_key(dest.id, Secret::new(second)).unwrap();
            let again = store
                .add(
                    "kick",
                    "rtmp://127.0.0.1:1936/live",
                    Secret::new("other-dest-key-445566"),
                )
                .unwrap();
            assert_eq!(again.id, 2);
            store.remove(again.id).unwrap();
            assert!(store.set_enabled(9, true).is_err());
            assert!(store
                .add("bad", "rtmp://127.0.0.1/live/secret-key", Secret::new("k"))
                .is_err());
            assert!(store
                .add("empty", "rtmp://127.0.0.1/live", Secret::new(""))
                .is_err());
        }
        let store = Store::open(&dir).unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "twitch");
        assert!(!list[0].enabled);
        assert_eq!(list[0].key.expose(), second);
        let added = store
            .add(
                "next",
                "rtmp://127.0.0.1/live",
                Secret::new("next-key-1234567890"),
            )
            .unwrap();
        assert_eq!(added.id, 3);
    }

    #[test]
    fn saved_file_has_no_plaintext_key_and_master_key_is_private() {
        let dir = scratch();
        let key = "disk-plaintext-key-51c0ffee-extra";
        let store = Store::open(&dir).unwrap();
        store
            .add("a", "rtmp://127.0.0.1:1935/live", Secret::new(key))
            .unwrap();
        store
            .add("b", "rtmp://127.0.0.1:1936/live", Secret::new(key))
            .unwrap();
        drop(store);
        let text = fs::read_to_string(dir.join(DEST_FILE)).unwrap();
        assert!(text.contains("rtmp://127.0.0.1:1935/live"));
        assert!(text.contains("\"ciphertext\""));
        assert!(!contains_key(&dir, key), "{text}");
        let mut ciphertexts = Vec::new();
        for line in text.lines() {
            if let Some(value) = line.trim().strip_prefix("\"ciphertext\": \"") {
                ciphertexts.push(value.trim_end_matches(['"', ',']).to_string());
            }
        }
        assert_eq!(ciphertexts.len(), 2);
        assert_ne!(ciphertexts[0], ciphertexts[1]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(MASTER_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext == "tmp")
            })
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn tampered_ciphertext_fails_and_keeps_the_file() {
        let dir = scratch();
        let key = "tamper-key-should-not-leak-33aa91";
        {
            let store = Store::open(&dir).unwrap();
            store
                .add("saved", "rtmp://127.0.0.1:1935/live", Secret::new(key))
                .unwrap();
        }
        let path = dir.join(DEST_FILE);
        let original = fs::read(&path).unwrap();
        let mut bytes = original.clone();
        let marker = b"\"ciphertext\": \"";
        let start = bytes
            .windows(marker.len())
            .position(|window| window == marker)
            .unwrap()
            + marker.len();
        bytes[start] = if bytes[start] == b'A' { b'B' } else { b'A' };
        fs::write(&path, &bytes).unwrap();
        let err = expect_open_err(&dir);
        assert!(
            err.contains("failed authentication") && err.contains("tampered"),
            "{err}"
        );
        assert!(!err.contains(key), "{err}");
        assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::write(&path, &original).unwrap();
        fs::write(dir.join(MASTER_FILE), [9u8; 32]).unwrap();
        let err = expect_open_err(&dir);
        assert!(err.contains("failed authentication"), "{err}");
        assert!(!err.contains(key), "{err}");
        assert!(dir.join(DEST_FILE).is_file());
        fs::remove_file(dir.join(MASTER_FILE)).unwrap();
        let err = expect_open_err(&dir);
        assert!(err.contains("master.key is missing"), "{err}");
        assert!(!dir.join(MASTER_FILE).exists());
        assert!(!err.contains(key), "{err}");
    }

    fn expect_open_err(dir: &Path) -> String {
        match Store::open(dir) {
            Err(err) => err,
            Ok(_) => panic!("store opened"),
        }
    }

    #[test]
    fn default_data_dir_uses_the_user_data_dir() {
        let dir = default_data_dir().unwrap();
        assert_eq!(
            dir.file_name().and_then(|name| name.to_str()),
            Some("streambot")
        );
    }
}
