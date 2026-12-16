use crate::model::{scrub_userinfo, DestId, Destination, PublishUrl, Secret, StoredId};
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
use zeroize::{Zeroize, Zeroizing};

const VERSION_V1: u32 = 1;
const VERSION_V2: u32 = 2;
const MASTER_FILE: &str = "master.key";
const DEST_FILE: &str = "destinations.json";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("unknown destination {0}")]
    Unknown(StoredId),
    #[error("destination store lock poisoned")]
    LockPoisoned,
    #[error("stream key is empty")]
    EmptyKey,
    #[error("destination id space exhausted")]
    IdExhausted,
    #[error("destination was not saved")]
    NotSaved,
    #[error("command-line destinations are not stored")]
    NotStored,
    #[error("could not find a user data directory; pass --data-dir or set STREAMBOT_DATA_DIR")]
    NoDataDir,
    #[error(transparent)]
    Parse(#[from] crate::model::ParseError),
    #[error("{0}")]
    Message(String),
}

fn message(text: impl Into<String>) -> Error {
    Error::Message(text.into())
}

/// Saved destinations. Stream keys are encrypted with XChaCha20-Poly1305.
///
/// The dashboard calls [`list`](Self::list), [`add`](Self::add),
/// [`remove`](Self::remove), [`set_enabled`](Self::set_enabled), and
/// [`set_key`](Self::set_key). Each change is on disk before it returns,
/// and the running relay applies it without restarting ingest.
pub struct Store {
    dest_path: PathBuf,
    master: Zeroizing<[u8; 32]>,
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
pub(crate) fn default_data_dir() -> Result<PathBuf, Error> {
    let base = dirs::data_dir().ok_or(Error::NoDataDir)?;
    Ok(base.join("streambot"))
}

impl Store {
    /// Open `dir`, creating it and the master key on first use.
    ///
    /// A file whose every stream key fails authentication is an error.
    /// One bad row is skipped. A version 1 file is rewritten as version 2.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, Error> {
        let dir = dir.as_ref();
        ensure_private_dir(dir)?;
        let key_path = dir.join(MASTER_FILE);
        let dest_path = dir.join(DEST_FILE);
        let master = load_master(&key_path, dest_path.is_file())?;
        let state = if dest_path.is_file() {
            let loaded = load_destinations(&master, &dest_path)?;
            for warning in &loaded.warnings {
                eprintln!("{warning}");
            }
            if loaded.rewrite {
                write_off_runtime(&master, &dest_path, &loaded.state)?;
            }
            loaded.state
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

    pub fn list(&self) -> Result<Vec<Destination>, Error> {
        Ok(self.lock()?.destinations.clone())
    }

    /// `url` is `rtmp://` or `rtmps://` `host[:port]/app` with no stream key.
    pub fn add(&self, name: &str, url: &str, key: Secret) -> Result<Destination, Error> {
        let name = name.to_string();
        let url = PublishUrl::parse(url)?;
        if key.expose().is_empty() {
            return Err(Error::EmptyKey);
        }
        self.update(move |state| {
            if state.next_id == u64::MAX {
                return Err(Error::IdExhausted);
            }
            let id = state.next_id;
            state.next_id += 1;
            let dest = Destination::try_new(DestId::stored(id), &name, url, key, true)?;
            state.destinations.push(dest.clone());
            Ok(Some(dest))
        })?
        .ok_or(Error::NotSaved)
    }

    pub fn remove(&self, id: StoredId) -> Result<(), Error> {
        self.update(|state| {
            let index = state
                .destinations
                .iter()
                .position(|dest| dest.id().as_stored() == Some(id))
                .ok_or(Error::Unknown(id))?;
            state.destinations.remove(index);
            Ok(Some(()))
        })?;
        Ok(())
    }

    pub fn set_enabled(&self, id: StoredId, enabled: bool) -> Result<(), Error> {
        self.update(|state| {
            let dest = state
                .destinations
                .iter_mut()
                .find(|dest| dest.id().as_stored() == Some(id))
                .ok_or(Error::Unknown(id))?;
            if dest.enabled() == enabled {
                return Ok(None);
            }
            dest.set_enabled(enabled);
            Ok(Some(()))
        })?;
        Ok(())
    }

    pub fn set_key(&self, id: StoredId, key: Secret) -> Result<(), Error> {
        if key.expose().is_empty() {
            return Err(Error::EmptyKey);
        }
        self.update(move |state| {
            let dest = state
                .destinations
                .iter_mut()
                .find(|dest| dest.id().as_stored() == Some(id))
                .ok_or(Error::Unknown(id))?;
            if dest.key() == &key {
                return Ok(None);
            }
            dest.set_key(key)?;
            Ok(Some(()))
        })?;
        Ok(())
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changes.subscribe()
    }

    fn update<T>(
        &self,
        change: impl FnOnce(&mut State) -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        let mut guard = self.lock()?;
        let mut next = guard.clone();
        let Some(value) = change(&mut next)? else {
            return Ok(None);
        };
        write_off_runtime(&self.master, &self.dest_path, &next)?;
        *guard = next;
        drop(guard);
        let _ = self.changes.send(());
        Ok(Some(value))
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, State>, Error> {
        self.inner.lock().map_err(|_| Error::LockPoisoned)
    }
}

fn load_master(path: &Path, dest_exists: bool) -> Result<Zeroizing<[u8; 32]>, Error> {
    if path.is_file() {
        return read_master(path);
    }
    if dest_exists {
        return Err(message(format!(
            "{MASTER_FILE} is missing but {DEST_FILE} exists; refusing to drop saved destinations"
        )));
    }
    create_master(path)
}

fn read_master(path: &Path) -> Result<Zeroizing<[u8; 32]>, Error> {
    let mut bytes =
        fs::read(path).map_err(|err| message(format!("read {}: {err}", path.display())))?;
    let result = (|| {
        if bytes.len() != 32 {
            return Err(message(format!(
                "{} is {} bytes, expected 32; refusing to continue",
                path.display(),
                bytes.len()
            )));
        }
        owner_only(path)?;
        let mut key = [0u8; 32];
        key.copy_from_slice(&bytes);
        let stored = Zeroizing::new(key);
        key.zeroize();
        Ok(stored)
    })();
    bytes.zeroize();
    result
}

fn create_master(path: &Path) -> Result<Zeroizing<[u8; 32]>, Error> {
    let mut key = random_bytes::<32>()?;
    let result = match open_new_private(path) {
        Ok(mut file) => (|| {
            file.write_all(&key)
                .map_err(|err| message(format!("write {}: {err}", path.display())))?;
            file.sync_all()
                .map_err(|err| message(format!("sync {}: {err}", path.display())))?;
            owner_only(path)?;
            sync_dir(path)?;
            Ok(Zeroizing::new(key))
        })(),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => read_master(path),
        Err(err) => Err(message(format!("create {}: {err}", path.display()))),
    };
    key.zeroize();
    result
}

struct Loaded {
    state: State,
    warnings: Vec<String>,
    rewrite: bool,
}

#[derive(Debug)]
enum DecodeErr {
    Auth,
    Invalid(String),
}

fn load_destinations(master: &[u8; 32], path: &Path) -> Result<Loaded, Error> {
    let bytes = fs::read(path).map_err(|err| message(format!("read {}: {err}", path.display())))?;
    let file: DiskFile = serde_json::from_slice(&bytes).map_err(|err| {
        message(format!(
            "{DEST_FILE} is not a valid destination store: {err}"
        ))
    })?;
    if file.version != VERSION_V1 && file.version != VERSION_V2 {
        return Err(message(format!(
            "{DEST_FILE} version {} is not supported",
            file.version
        )));
    }
    let mut seen = std::collections::HashSet::new();
    let mut destinations = Vec::with_capacity(file.destinations.len());
    let mut warnings = Vec::new();
    let mut auth_ids = Vec::new();
    for disk in &file.destinations {
        if disk.id == 0 || disk.id >= file.next_id || !seen.insert(disk.id) {
            return Err(message(format!(
                "{DEST_FILE} has a duplicate or out-of-range id {}; refusing to load",
                disk.id
            )));
        }
        match decode_dest(master, disk, file.version) {
            Ok(dest) => destinations.push(dest),
            Err(DecodeErr::Auth) => {
                auth_ids.push(disk.id);
                warnings.push(skip_warning(disk.id, "stream key failed authentication"));
            }
            Err(DecodeErr::Invalid(reason)) => {
                warnings.push(skip_warning(disk.id, &reason));
            }
        }
    }
    if destinations.is_empty() && !auth_ids.is_empty() {
        return Err(message(auth_error(auth_ids[0])));
    }
    if file.version == VERSION_V1 && !auth_ids.is_empty() {
        return Err(message(auth_error(auth_ids[0])));
    }
    Ok(Loaded {
        state: State {
            next_id: file.next_id,
            destinations,
        },
        warnings,
        rewrite: file.version == VERSION_V1,
    })
}

fn skip_warning(id: u64, reason: &str) -> String {
    format!(
        "streambot: skipping destination {id}: {}",
        scrub_userinfo(reason)
    )
}

fn auth_error(id: u64) -> String {
    format!(
        "destination {id}: stream key failed authentication; the master key does not match or {DEST_FILE} was tampered"
    )
}

fn write_destinations(master: &[u8; 32], path: &Path, state: &State) -> Result<(), Error> {
    let mut destinations = Vec::with_capacity(state.destinations.len());
    for dest in &state.destinations {
        destinations.push(encrypt_dest(master, dest)?);
    }
    let file = DiskFile {
        version: VERSION_V2,
        next_id: state.next_id,
        destinations,
    };
    let mut bytes = serde_json::to_vec_pretty(&file)
        .map_err(|err| message(format!("encode {DEST_FILE}: {err}")))?;
    bytes.push(b'\n');
    atomic_write(path, &bytes)
}

fn aad_v1(id: u64) -> [u8; 8] {
    id.to_le_bytes()
}

/// Binds id, canonical URL, name, and enabled. Toggle rewrites the ciphertext,
/// so enabled can change without a separate decrypt path.
fn aad_v2(id: u64, url: &str, name: &str, enabled: bool) -> Vec<u8> {
    let url = url.as_bytes();
    let name = name.as_bytes();
    let mut out = Vec::with_capacity(8 + 4 + url.len() + 4 + name.len() + 1);
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&(url.len() as u32).to_le_bytes());
    out.extend_from_slice(url);
    out.extend_from_slice(&(name.len() as u32).to_le_bytes());
    out.extend_from_slice(name);
    out.push(u8::from(enabled));
    out
}

fn stored_raw(dest: &Destination) -> Result<u64, Error> {
    dest.id()
        .as_stored()
        .map(StoredId::raw)
        .ok_or(Error::NotStored)
}

fn encrypt_dest(master: &[u8; 32], dest: &Destination) -> Result<DiskDest, Error> {
    let id = stored_raw(dest)?;
    let aad = aad_v2(id, dest.url(), dest.name(), dest.enabled());
    let (nonce, ciphertext) = seal(master, &aad, dest.key().expose()).map_err(|_| {
        message(format!(
            "destination {id}: failed to encrypt the stream key"
        ))
    })?;
    Ok(DiskDest {
        id,
        name: dest.name().to_string(),
        url: dest.url().to_string(),
        enabled: dest.enabled(),
        nonce,
        ciphertext,
    })
}

fn seal(master: &[u8; 32], aad: &[u8], key: &str) -> Result<(String, String), Error> {
    let nonce_raw = random_bytes::<24>()?;
    let nonce = xnonce(&nonce_raw)?;
    let cipher = cipher(master)?;
    let ciphertext = cipher
        .encrypt(
            &nonce,
            Payload {
                msg: key.as_bytes(),
                aad,
            },
        )
        .map_err(|_| message("failed to encrypt the stream key"))?;
    Ok((STANDARD.encode(nonce_raw), STANDARD.encode(ciphertext)))
}

fn decode_dest(master: &[u8; 32], disk: &DiskDest, version: u32) -> Result<Destination, DecodeErr> {
    if version == VERSION_V1 {
        let key = open_secret(master, disk, &aad_v1(disk.id))?;
        let url =
            PublishUrl::parse(&disk.url).map_err(|err| DecodeErr::Invalid(err.to_string()))?;
        return Destination::try_new(DestId::stored(disk.id), &disk.name, url, key, disk.enabled)
            .map_err(|err| DecodeErr::Invalid(err.to_string()));
    }
    let url = PublishUrl::parse(&disk.url).map_err(|err| DecodeErr::Invalid(err.to_string()))?;
    let aad = aad_v2(disk.id, url.as_str(), &disk.name, disk.enabled);
    let key = open_secret(master, disk, &aad)?;
    Destination::try_new(DestId::stored(disk.id), &disk.name, url, key, disk.enabled)
        .map_err(|err| DecodeErr::Invalid(err.to_string()))
}

fn open_secret(master: &[u8; 32], disk: &DiskDest, aad: &[u8]) -> Result<Secret, DecodeErr> {
    let nonce_raw = STANDARD
        .decode(disk.nonce.trim())
        .map_err(|_| DecodeErr::Auth)?;
    let ciphertext = STANDARD
        .decode(disk.ciphertext.trim())
        .map_err(|_| DecodeErr::Auth)?;
    let nonce = xnonce(&nonce_raw).map_err(|_| DecodeErr::Auth)?;
    let cipher = cipher(master).map_err(|_| DecodeErr::Auth)?;
    let plain = cipher
        .decrypt(
            &nonce,
            Payload {
                msg: &ciphertext,
                aad,
            },
        )
        .map_err(|_| DecodeErr::Auth)?;
    secret_from_plain(plain)
}

fn secret_from_plain(plain: Vec<u8>) -> Result<Secret, DecodeErr> {
    let mut plain = Zeroizing::new(plain);
    match String::from_utf8(std::mem::take(&mut *plain)) {
        Ok(text) => Ok(Secret::new(text)),
        Err(err) => {
            let mut bad = err.into_bytes();
            bad.zeroize();
            Err(DecodeErr::Invalid(
                "decrypted stream key is not utf-8".into(),
            ))
        }
    }
}

fn cipher(master: &[u8; 32]) -> Result<XChaCha20Poly1305, Error> {
    XChaCha20Poly1305::new_from_slice(master).map_err(|_| message("master key must be 32 bytes"))
}

fn xnonce(bytes: &[u8]) -> Result<XNonce, Error> {
    let array: [u8; 24] = bytes
        .try_into()
        .map_err(|_| message("stream key nonce must be 24 bytes"))?;
    Ok(array.into())
}

fn random_bytes<const N: usize>() -> Result<[u8; N], Error> {
    let mut bytes = [0u8; N];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|err| message(format!("read system random: {err}")))?;
    Ok(bytes)
}

/// `spawn_blocking` keeps the write off the runtime. A private worker would be a second queue to shut down.
fn write_off_runtime(
    master: &Zeroizing<[u8; 32]>,
    path: &Path,
    state: &State,
) -> Result<(), Error> {
    let master = master.clone();
    let path = path.to_path_buf();
    let state = state.clone();
    let work = move || write_destinations(&master, &path, &state);
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return work();
    };
    if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
        return work();
    }
    tokio::task::block_in_place(|| {
        handle.block_on(async move {
            match tokio::task::spawn_blocking(work).await {
                Ok(result) => result,
                Err(err) => Err(message(format!("store write stopped: {err}"))),
            }
        })
    })
}

fn ensure_private_dir(dir: &Path) -> Result<(), Error> {
    fs::create_dir_all(dir)
        .map_err(|err| message(format!("create data dir {}: {err}", dir.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|err| message(format!("set permissions on {}: {err}", dir.display())))?;
    }
    Ok(())
}

fn replace_file(from: &Path, to: &Path) -> Result<(), Error> {
    let replaced = {
        #[cfg(windows)]
        {
            replace_file_windows(from, to)
        }
        #[cfg(not(windows))]
        {
            fs::rename(from, to)
        }
    };
    replaced.map_err(|err| message(format!("replace {}: {err}", to.display())))
}

#[cfg(windows)]
fn replace_file_windows(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let mut from_w: Vec<u16> = from.as_os_str().encode_wide().collect();
    from_w.push(0);
    let mut to_w: Vec<u16> = to.as_os_str().encode_wide().collect();
    to_w.push(0);
    const MOVEFILE_REPLACE_EXISTING: u32 = 1;
    const MOVEFILE_WRITE_THROUGH: u32 = 8;
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    let ok = unsafe {
        MoveFileExW(
            from_w.as_ptr(),
            to_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("store");
    let tmp = parent.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let write = (|| -> Result<(), Error> {
        let mut file = open_truncate_private(&tmp)?;
        file.write_all(bytes)
            .map_err(|err| message(format!("write {}: {err}", tmp.display())))?;
        file.sync_all()
            .map_err(|err| message(format!("sync {}: {err}", tmp.display())))?;
        Ok(())
    })();
    if let Err(err) = write {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = replace_file(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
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

fn open_truncate_private(path: &Path) -> Result<fs::File, Error> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .map_err(|err| message(format!("open {}: {err}", path.display())))
}

fn owner_only(path: &Path) -> Result<(), Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|err| message(format!("set permissions on {}: {err}", path.display())))
    }
    #[cfg(not(unix))]
    {
        // Windows has no Unix mode bits; the key file inherits the creating user's ACL.
        let _ = path;
        Ok(())
    }
}

fn sync_dir(path: &Path) -> Result<(), Error> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    let dir = fs::File::open(parent)
        .map_err(|err| message(format!("open {}: {err}", parent.display())))?;
    dir.sync_all()
        .map_err(|err| message(format!("sync {}: {err}", parent.display())))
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

    #[cfg(unix)]
    #[test]
    fn data_dir_is_mode_0700() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let _store = Store::open(&dir).unwrap();
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn master_key_and_decrypt_buffer_zeroize_on_drop() {
        let mut slot = std::mem::ManuallyDrop::new(Zeroizing::new([0xABu8; 32]));
        let ptr: *const u8 = (*slot).as_ptr();
        unsafe {
            std::ptr::drop_in_place(&mut *slot);
            assert!(std::slice::from_raw_parts(ptr, 32)
                .iter()
                .all(|byte| *byte == 0));
        }

        let mut bad = vec![0xff, 0xfe, 0xfd, 0xfc];
        let ptr = bad.as_ptr();
        let len = bad.len();
        let err = String::from_utf8(std::mem::take(&mut bad)).unwrap_err();
        let mut owned = err.into_bytes();
        owned.zeroize();
        assert_eq!(
            unsafe { std::slice::from_raw_parts(ptr, len) },
            &[0, 0, 0, 0]
        );
        assert!(matches!(
            secret_from_plain(vec![0xff, 0xfe]),
            Err(DecodeErr::Invalid(_))
        ));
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

    fn store_writes_take_stored_id(store: &Store, id: StoredId, key: Secret) {
        let _ = store.remove(id);
        let _ = store.set_enabled(id, false);
        let _ = store.set_key(id, key);
    }

    #[test]
    fn a_cli_id_cannot_be_passed_to_the_store() {
        let dir = scratch();
        let store = Store::open(&dir).unwrap();
        let err = store.remove(StoredId::new(4)).unwrap_err().to_string();
        assert!(err.contains("unknown destination 4"), "{err}");
        store_writes_take_stored_id(&store, StoredId::new(4), Secret::new("unused-key"));
        assert_ne!(DestId::stored(4), DestId::cli(4));
        assert!(DestId::cli(4).as_stored().is_none());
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
            assert_eq!(dest.id(), DestId::stored(1));
            assert_eq!(dest.url(), "rtmp://live.example:1935/app");
            assert!(dest.enabled());
            store.set_enabled(dest.stored_id().unwrap(), false).unwrap();
            store
                .set_key(dest.stored_id().unwrap(), Secret::new(second))
                .unwrap();
            let again = store
                .add(
                    "kick",
                    "rtmp://127.0.0.1:1936/live",
                    Secret::new("other-dest-key-445566"),
                )
                .unwrap();
            assert_eq!(again.id(), DestId::stored(2));
            store.remove(again.stored_id().unwrap()).unwrap();
            assert!(store.set_enabled(StoredId::new(9), true).is_err());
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
        assert_eq!(list[0].name(), "twitch");
        assert!(!list[0].enabled());
        assert_eq!(list[0].key().expose(), second);
        let added = store
            .add(
                "next",
                "rtmp://127.0.0.1/live",
                Secret::new("next-key-1234567890"),
            )
            .unwrap();
        assert_eq!(added.id(), DestId::stored(3));
        let text = fs::read_to_string(dir.join(DEST_FILE)).unwrap();
        assert!(text.contains("\"version\": 2"), "{text}");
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
            Err(err) => err.to_string(),
            Ok(_) => panic!("store opened"),
        }
    }

    fn read_master_bytes(dir: &Path) -> [u8; 32] {
        let bytes = fs::read(dir.join(MASTER_FILE)).unwrap();
        bytes.as_slice().try_into().unwrap()
    }

    fn disk_file(dir: &Path) -> DiskFile {
        let bytes = fs::read(dir.join(DEST_FILE)).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn write_disk(dir: &Path, file: &DiskFile) {
        let mut bytes = serde_json::to_vec_pretty(file).unwrap();
        bytes.push(b'\n');
        fs::write(dir.join(DEST_FILE), bytes).unwrap();
    }

    #[test]
    fn version_one_migrates_and_a_bad_row_is_skipped() {
        let dir = scratch();
        Store::open(&dir).unwrap();
        let master = read_master_bytes(&dir);
        let good_key = "migrate-good-key-77aa19cc";
        let bad_key = "migrate-bad-key-should-not-appear";
        let rows = [
            (1u64, "good", "rtmp://127.0.0.1:1935/live", good_key),
            (2, "empty", "rtmp://127.0.0.1:1935/live", ""),
            (3, "bad\nname", "rtmp://127.0.0.1:1936/live", bad_key),
            (
                4,
                "path",
                "rtmp://127.0.0.1:1936/live/path-secret-zz",
                "path-secret-zz",
            ),
            (
                5,
                "userinfo",
                "rtmp://user:s3cret@127.0.0.1:1937/live",
                "userinfo-secret-qq",
            ),
        ];
        let destinations = rows
            .iter()
            .map(|(id, name, url, key)| {
                let (nonce, ciphertext) = seal(&master, &aad_v1(*id), key).unwrap();
                DiskDest {
                    id: *id,
                    name: (*name).into(),
                    url: (*url).into(),
                    enabled: true,
                    nonce,
                    ciphertext,
                }
            })
            .collect();
        write_disk(
            &dir,
            &DiskFile {
                version: VERSION_V1,
                next_id: 6,
                destinations,
            },
        );

        let loaded = load_destinations(&master, &dir.join(DEST_FILE)).unwrap();
        assert_eq!(loaded.state.destinations.len(), 1);
        assert_eq!(loaded.state.destinations[0].name(), "good");
        assert_eq!(loaded.state.destinations[0].key().expose(), good_key);
        let warning = loaded.warnings.join("\n");
        assert!(warning.contains("skipping destination 2"), "{warning}");
        assert!(warning.contains("skipping destination 3"), "{warning}");
        assert!(warning.contains("skipping destination 4"), "{warning}");
        assert!(warning.contains("skipping destination 5"), "{warning}");
        assert!(!warning.contains(bad_key), "{warning}");
        assert!(!warning.contains("path-secret-zz"), "{warning}");
        assert!(!warning.contains("s3cret"), "{warning}");
        assert!(!warning.contains("userinfo-secret-qq"), "{warning}");
        assert!(!warning.contains("127.0.0.1:1937"), "{warning}");
        assert!(
            loaded.warnings.iter().all(|w| !w.contains('\n')),
            "{warning}"
        );
        assert!(!warning.contains("bad\nname"), "{warning}");
        assert!(loaded.rewrite);

        let store = Store::open(&dir).unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].key().expose(), good_key);
        let migrated = disk_file(&dir);
        assert_eq!(migrated.version, VERSION_V2);
        assert_eq!(migrated.destinations.len(), 1);
        let row = &migrated.destinations[0];
        let v2 = open_secret(
            &master,
            row,
            &aad_v2(row.id, &row.url, &row.name, row.enabled),
        )
        .unwrap();
        assert_eq!(v2.expose(), good_key);
        assert!(open_secret(&master, row, &aad_v1(row.id)).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(DEST_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn swapped_v2_url_is_skipped_and_the_other_row_loads() {
        let dir = scratch();
        let key_one = "swap-url-key-one-1881aa";
        let key_two = "swap-url-key-two-2992bb";
        {
            let store = Store::open(&dir).unwrap();
            store
                .add("one", "rtmp://127.0.0.1:1/live", Secret::new(key_one))
                .unwrap();
            store
                .add("two", "rtmp://127.0.0.1:2/live", Secret::new(key_two))
                .unwrap();
        }
        let before = fs::read(dir.join(DEST_FILE)).unwrap();
        let mut file = disk_file(&dir);
        file.destinations[0].url = "rtmp://127.0.0.1:9/live".into();
        write_disk(&dir, &file);
        let master = read_master_bytes(&dir);
        let loaded = load_destinations(&master, &dir.join(DEST_FILE)).unwrap();
        assert_eq!(loaded.state.destinations.len(), 1);
        assert_eq!(loaded.state.destinations[0].name(), "two");
        assert_eq!(loaded.state.destinations[0].key().expose(), key_two);
        let warning = loaded.warnings.join("\n");
        assert!(warning.contains("failed authentication"), "{warning}");
        assert!(!warning.contains(key_one), "{warning}");
        assert!(!warning.contains(key_two), "{warning}");
        assert!(!loaded.rewrite);
        let store = Store::open(&dir).unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].key().expose(), key_two);
        let after = disk_file(&dir);
        assert_eq!(after.destinations.len(), 2);
        assert_eq!(after.destinations[0].url, "rtmp://127.0.0.1:9/live");
        assert_ne!(fs::read(dir.join(DEST_FILE)).unwrap(), before);
    }

    #[test]
    fn flipping_enabled_on_disk_fails_that_rows_tag() {
        let dir = scratch();
        let keep = "enabled-keep-key-4411aa";
        let flip = "enabled-flip-key-5522bb";
        {
            let store = Store::open(&dir).unwrap();
            store
                .add("keep", "rtmp://127.0.0.1:1/live", Secret::new(keep))
                .unwrap();
            store
                .add("flip", "rtmp://127.0.0.1:2/live", Secret::new(flip))
                .unwrap();
        }
        let mut file = disk_file(&dir);
        file.destinations[1].enabled = false;
        write_disk(&dir, &file);
        let master = read_master_bytes(&dir);
        let loaded = load_destinations(&master, &dir.join(DEST_FILE)).unwrap();
        assert_eq!(loaded.state.destinations.len(), 1);
        assert_eq!(loaded.state.destinations[0].name(), "keep");
        assert_eq!(loaded.state.destinations[0].key().expose(), keep);
        let warning = loaded.warnings.join("\n");
        assert!(warning.contains("failed authentication"), "{warning}");
        assert!(!warning.contains(flip), "{warning}");
        assert!(!loaded.rewrite);
        let store = Store::open(&dir).unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].key().expose(), keep);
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
