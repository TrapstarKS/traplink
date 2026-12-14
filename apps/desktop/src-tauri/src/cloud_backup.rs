use crate::{
    model::{validate_server_url, Backup},
    state::Core,
    storage::BackupDocument,
};
use argon2::{Algorithm, Argon2, Block, Params, Version};
use base64::{engine::general_purpose::STANDARD, Engine};
use chacha20poly1305::{aead::AeadInPlace, KeyInit, XChaCha20Poly1305, XNonce};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::Write,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
use zeroize::Zeroizing;

const MAX_PLAINTEXT: usize = 5 * 1024 * 1024;
const TAG_BYTES: usize = 16;
const MAX_CIPHERTEXT: usize = MAX_PLAINTEXT + TAG_BYTES;
const MAX_ENCODED_CIPHERTEXT: usize = MAX_CIPHERTEXT.div_ceil(3) * 4;
const MAX_ENVELOPE_JSON: usize = 8 * 1024 * 1024;
const MAX_RESPONSE_JSON: usize = MAX_ENVELOPE_JSON + 4096;
const MAX_PASSPHRASE_BYTES: usize = 1024;
const DECRYPT_ERROR: &str = "Cannot decrypt this backup. Check its passphrase and try again.";
const INVALID_COPY: &str =
    "The online copy cannot be read. Save a new copy from a computer that has your profiles.";
const AAD: &[u8] = b"TrapLink cloud backup v1 | Argon2id v19 m=65536 t=3 p=1 | XChaCha20Poly1305";

static CRYPTO_GATE: Semaphore = Semaphore::const_new(1);
/// How long a downloaded copy is kept for another passphrase attempt.
const KEEP_DOWNLOAD_FOR: Duration = Duration::from_secs(10 * 60);
/// A kept copy that failed to decrypt this often is dropped, so the next attempt downloads
/// the current copy, which another computer may have replaced with a new passphrase.
const KEEP_DOWNLOAD_FAILURES: u8 = 2;

/// The encrypted copy downloaded for the Recover dialog, so a mistyped passphrase can be
/// retried without downloading it again. Ciphertext only, never the passphrase or plaintext,
/// and only for the account (server and device) that downloaded it.
struct Downloaded {
    server: String,
    device_id: String,
    envelope: Arc<Envelope>,
    at: Instant,
    failures: u8,
}
static DOWNLOADED: Mutex<Vec<Downloaded>> = Mutex::new(Vec::new());

fn kept_download(account: &CloudAccount) -> Option<Arc<Envelope>> {
    let mut kept = DOWNLOADED.lock().ok()?;
    kept.retain(|entry| entry.at.elapsed() < KEEP_DOWNLOAD_FOR);
    kept.iter()
        .find(|entry| entry.server == account.server && entry.device_id == account.device_id)
        .map(|entry| entry.envelope.clone())
}

fn keep_download(account: &CloudAccount, envelope: Arc<Envelope>) {
    if let Ok(mut kept) = DOWNLOADED.lock() {
        kept.retain(|entry| entry.server != account.server || entry.device_id != account.device_id);
        kept.push(Downloaded {
            server: account.server.clone(),
            device_id: account.device_id.clone(),
            envelope,
            at: Instant::now(),
            failures: 0,
        });
    }
}

/// Counts a failed decryption of the kept `envelope` and drops it after the last allowed one.
fn kept_download_failed(envelope: &Arc<Envelope>) {
    if let Ok(mut kept) = DOWNLOADED.lock() {
        kept.retain_mut(|entry| {
            if !Arc::ptr_eq(&entry.envelope, envelope) {
                return true;
            }
            entry.failures = entry.failures.saturating_add(1);
            entry.failures < KEEP_DOWNLOAD_FAILURES
        });
    }
}

/// Forgets the copy downloaded for this account, for example after signing out.
pub(crate) fn discard_download_for(server: &str, device_id: &str) {
    if let Ok(mut kept) = DOWNLOADED.lock() {
        kept.retain(|entry| entry.server != server || entry.device_id != device_id);
    }
}

/// What a cloud backup operation is doing, sent to the window while it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudPhase {
    Encrypting,
    Uploading,
    Verifying,
    Downloading,
    Decrypting,
    Saving,
}

/// The account's saved copy as the server describes it. Fields the server did not send, or
/// sent in an invalid form, are left out instead of guessed.
#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CloudBackupStatus {
    pub updated_at: Option<String>,
    pub bytes: Option<usize>,
    pub from_this_computer: bool,
    /// The computer that saved it, when the account still lists that computer.
    pub saved_by: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u32,
    algorithm: String,
    salt: String,
    nonce: String,
    ciphertext: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudBackupMetadata {
    pub updated_at: String,
    pub bytes: usize,
    pub sha256: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadResponse {
    backup: Envelope,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    bytes: Option<usize>,
    #[serde(default)]
    updated_by: Option<String>,
}

struct CloudAccount {
    endpoint: url::Url,
    token: Zeroizing<String>,
    server: String,
    device_id: String,
}

fn cloud_account(core: &Core) -> Result<CloudAccount, String> {
    let guard = core
        .account
        .lock()
        .map_err(|_| "Account lock unavailable.")?;
    let account = guard
        .as_ref()
        .ok_or("Sign in before using cloud backups.")?;
    let origin = validate_server_url(&account.server)?;
    if origin.path() != "/" {
        return Err("The authentication server must use an origin without a path.".into());
    }
    if account.token.is_empty() || account.token.len() > 8192 {
        return Err("Sign in again before using cloud backups.".into());
    }
    Ok(CloudAccount {
        endpoint: origin
            .join("/api/v1/backups/latest")
            .map_err(|_| "Invalid cloud endpoint.")?,
        token: Zeroizing::new(account.token.clone()),
        server: account.server.clone(),
        device_id: account.device_id.clone(),
    })
}

fn validate_passphrase(passphrase: &str) -> Result<(), String> {
    if passphrase.len() > MAX_PASSPHRASE_BYTES
        || passphrase.chars().count() < 12
        || passphrase.trim().is_empty()
    {
        return Err(
            "Use a backup passphrase of at least 12 characters and at most 1024 bytes.".into(),
        );
    }
    Ok(())
}

fn derive_key(passphrase: &str, salt: &[u8; 16]) -> Result<Zeroizing<[u8; 32]>, String> {
    let params =
        Params::new(65_536, 3, 1, Some(32)).map_err(|_| "Backup encryption is unavailable.")?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    let mut workspace = Zeroizing::new(vec![Block::default(); 65_536]);
    argon
        .hash_password_into_with_memory(passphrase.as_bytes(), salt, &mut *key, &mut *workspace)
        .map_err(|_| "Backup encryption is unavailable.")?;
    Ok(key)
}

struct BoundedBuffer {
    bytes: Zeroizing<Vec<u8>>,
    max: usize,
}
impl Write for BoundedBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.max.saturating_sub(self.bytes.len()) {
            return Err(std::io::Error::other("Cloud backup size limit exceeded."));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialize_bounded<T: Serialize>(value: &T, max: usize) -> Result<Zeroizing<Vec<u8>>, String> {
    let mut writer = BoundedBuffer {
        bytes: Zeroizing::new(Vec::new()),
        max,
    };
    serde_json::to_writer(&mut writer, value).map_err(|_| {
        "This backup exceeds the 5 MiB cloud limit or cannot be encoded.".to_string()
    })?;
    Ok(writer.bytes)
}

fn encrypt_document(
    document: BackupDocument,
    passphrase: Zeroizing<String>,
) -> Result<Envelope, String> {
    validate_passphrase(&passphrase)?;
    document.validate()?;
    let mut plaintext = serialize_bounded(&document, MAX_PLAINTEXT)?;
    let mut salt = [0u8; 16];
    let mut nonce = [0u8; 24];
    rand::rngs::OsRng
        .try_fill_bytes(&mut salt)
        .map_err(|_| "Secure randomness is unavailable.")?;
    rand::rngs::OsRng
        .try_fill_bytes(&mut nonce)
        .map_err(|_| "Secure randomness is unavailable.")?;
    let key = derive_key(&passphrase, &salt)?;
    let cipher = XChaCha20Poly1305::new_from_slice(&*key)
        .map_err(|_| "Backup encryption is unavailable.")?;
    plaintext.reserve(TAG_BYTES);
    cipher
        .encrypt_in_place(XNonce::from_slice(&nonce), AAD, &mut *plaintext)
        .map_err(|_| "Cannot encrypt the backup.")?;
    Ok(Envelope {
        version: 1,
        algorithm: "xchacha20poly1305".into(),
        salt: STANDARD.encode(salt),
        nonce: STANDARD.encode(nonce),
        ciphertext: STANDARD.encode(&*plaintext),
    })
}

fn decrypt_document(
    envelope: &Envelope,
    passphrase: Zeroizing<String>,
) -> Result<BackupDocument, String> {
    validate_passphrase(&passphrase)?;
    if envelope.version != 1
        || envelope.algorithm != "xchacha20poly1305"
        || envelope.salt.len() != 24
        || envelope.nonce.len() != 32
        || envelope.ciphertext.len() > MAX_ENCODED_CIPHERTEXT
        || envelope.ciphertext.len() < 24
    {
        return Err(DECRYPT_ERROR.into());
    }
    let mut salt = [0u8; 16];
    let mut nonce = [0u8; 24];
    if STANDARD
        .decode_slice(&envelope.salt, &mut salt)
        .map_err(|_| DECRYPT_ERROR)?
        != salt.len()
        || STANDARD
            .decode_slice(&envelope.nonce, &mut nonce)
            .map_err(|_| DECRYPT_ERROR)?
            != nonce.len()
    {
        return Err(DECRYPT_ERROR.into());
    }
    let mut plaintext = Zeroizing::new(
        STANDARD
            .decode(&envelope.ciphertext)
            .map_err(|_| DECRYPT_ERROR)?,
    );
    if plaintext.len() > MAX_CIPHERTEXT || plaintext.len() < TAG_BYTES {
        return Err(DECRYPT_ERROR.into());
    }
    let key = derive_key(&passphrase, &salt).map_err(|_| DECRYPT_ERROR)?;
    let cipher = XChaCha20Poly1305::new_from_slice(&*key).map_err(|_| DECRYPT_ERROR)?;
    cipher
        .decrypt_in_place(XNonce::from_slice(&nonce), AAD, &mut *plaintext)
        .map_err(|_| DECRYPT_ERROR)?;
    if plaintext.len() > MAX_PLAINTEXT {
        return Err(DECRYPT_ERROR.into());
    }
    let document: BackupDocument = serde_json::from_slice(&plaintext).map_err(|_| DECRYPT_ERROR)?;
    document.validate().map_err(|_| DECRYPT_ERROR)?;
    Ok(document)
}

fn status_error(status: reqwest::StatusCode) -> String {
    match status.as_u16() {
        401 | 403 => "Sign in again before using cloud backups.".into(),
        404 => "No cloud backup has been saved for this account.".into(),
        413 => "The encrypted backup exceeds this server's size limit.".into(),
        429 => "Too many cloud backup requests. Wait and try again.".into(),
        _ => format!(
            "The cloud backup request failed (HTTP {}).",
            status.as_u16()
        ),
    }
}

/// An exact 401 means the server no longer accepts this computer's credential, so forget it.
/// 403, 5xx and network errors keep the credential.
fn forget_if_unauthorized(
    core: &Core,
    token: &str,
    response: &reqwest::Response,
) -> Result<(), String> {
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        crate::auth::forget_rejected_credential(core, token);
        return Err(crate::auth::SIGNED_OUT_MESSAGE.into());
    }
    Ok(())
}

async fn bounded_response(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>, String> {
    if !response.status().is_success() {
        return Err(status_error(response.status()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > max as u64)
    {
        return Err("The cloud response exceeds the supported size limit.".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Cannot read the cloud backup response.")?
    {
        if chunk.len() > max.saturating_sub(bytes.len()) {
            return Err("The cloud response exceeds the supported size limit.".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Downloads the account's copy, or returns None when no copy is saved. Call with `auth_gate`
/// held.
async fn download(core: &Core, account: &CloudAccount) -> Result<Option<Vec<u8>>, String> {
    let response = core
        .client
        .get(account.endpoint.clone())
        .bearer_auth(account.token.as_str())
        .send()
        .await
        .map_err(|_| "Cannot reach the cloud backup server.")?;
    forget_if_unauthorized(core, &account.token, &response)?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    bounded_response(response, MAX_RESPONSE_JSON)
        .await
        .map(Some)
}

fn parse_download(bytes: &[u8]) -> Option<DownloadResponse> {
    serde_json::from_slice(bytes).ok()
}

async fn decrypt(
    envelope: Arc<Envelope>,
    passphrase: Zeroizing<String>,
) -> Result<BackupDocument, String> {
    let crypto_guard = CRYPTO_GATE
        .acquire()
        .await
        .map_err(|_| "Backup decryption is unavailable.")?;
    tokio::task::spawn_blocking(move || {
        let _crypto_guard = crypto_guard;
        decrypt_document(&envelope, passphrase)
    })
    .await
    .map_err(|_| DECRYPT_ERROR.to_string())?
}

async fn save_reporting(
    core: &Arc<Core>,
    id: &str,
    passphrase: String,
    progress: impl Fn(CloudPhase),
) -> Result<CloudBackupMetadata, String> {
    let passphrase = Zeroizing::new(passphrase);
    validate_passphrase(&passphrase)?;
    let _account_guard = core.auth_gate.lock().await;
    let account = cloud_account(core)?;
    let path = crate::storage::backup_path(&core.directory, id)?;
    let crypto_guard = CRYPTO_GATE
        .acquire()
        .await
        .map_err(|_| "Backup encryption is unavailable.")?;
    progress(CloudPhase::Encrypting);
    let envelope = tokio::task::spawn_blocking(move || {
        let _crypto_guard = crypto_guard;
        let document: BackupDocument = crate::storage::read_document(&path)?;
        encrypt_document(document, passphrase)
    })
    .await
    .map_err(|_| "Cannot prepare this cloud backup.")??;
    let body = serialize_bounded(&envelope, MAX_ENVELOPE_JSON)?;
    let expected_bytes = body.len();
    let expected_hash = format!("{:x}", Sha256::digest(&*body));
    progress(CloudPhase::Uploading);
    let response = core
        .client
        .put(account.endpoint.clone())
        .bearer_auth(account.token.as_str())
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_vec())
        .send()
        .await
        .map_err(|_| "Cannot reach the cloud backup server.")?;
    forget_if_unauthorized(core, &account.token, &response)?;
    let bytes = bounded_response(response, 4096).await?;
    progress(CloudPhase::Verifying);
    let metadata: CloudBackupMetadata =
        serde_json::from_slice(&bytes).map_err(|_| "Invalid cloud backup confirmation.")?;
    if metadata.bytes != expected_bytes
        || metadata.sha256 != expected_hash
        || metadata.bytes > MAX_ENVELOPE_JSON
        || metadata.sha256.len() != 64
        || !metadata
            .sha256
            .bytes()
            .all(|value| value.is_ascii_hexdigit())
        || chrono::DateTime::parse_from_rfc3339(&metadata.updated_at).is_err()
    {
        return Err("Invalid cloud backup confirmation.".into());
    }
    // The account's copy changed, so a copy downloaded before is out of date.
    discard_download_for(&account.server, &account.device_id);
    Ok(metadata)
}

/// Downloads the account's copy and returns what the server says about it, or None when no
/// copy is saved. With `keep`, the ciphertext stays in memory so `recover` can use it.
pub async fn check(core: &Arc<Core>, keep: bool) -> Result<Option<CloudBackupStatus>, String> {
    let _account_guard = core.auth_gate.lock().await;
    let account = cloud_account(core)?;
    let Some(bytes) = download(core, &account).await? else {
        discard_download_for(&account.server, &account.device_id);
        return Ok(None);
    };
    let download = parse_download(&bytes).ok_or(INVALID_COPY)?;
    drop(bytes);
    let saved_by_id = download
        .updated_by
        .as_deref()
        .and_then(|id| uuid::Uuid::parse_str(id).ok());
    let from_this_computer =
        saved_by_id.is_some() && saved_by_id == uuid::Uuid::parse_str(&account.device_id).ok();
    let saved_by = match saved_by_id {
        Some(id) if !from_this_computer => crate::auth::device_name(core, &id).await,
        _ => None,
    };
    let status = CloudBackupStatus {
        updated_at: download
            .updated_at
            .filter(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok()),
        bytes: download.bytes.filter(|bytes| *bytes <= MAX_ENVELOPE_JSON),
        from_this_computer,
        saved_by,
    };
    if keep {
        keep_download(&account, Arc::new(download.backup));
    }
    Ok(Some(status))
}

/// Decrypts the account's copy, using the one `check` kept if there is one, and adds it to the
/// local backups. After a wrong passphrase the downloaded copy is kept for another attempt;
/// after a second failure it is downloaded again.
pub async fn recover(
    core: &Arc<Core>,
    passphrase: String,
    progress: impl Fn(CloudPhase),
) -> Result<Backup, String> {
    let passphrase = Zeroizing::new(passphrase);
    validate_passphrase(&passphrase)?;
    let _account_guard = core.auth_gate.lock().await;
    let account = cloud_account(core)?;
    let envelope = match kept_download(&account) {
        Some(envelope) => envelope,
        None => {
            progress(CloudPhase::Downloading);
            let bytes = download(core, &account)
                .await?
                .ok_or_else(|| status_error(reqwest::StatusCode::NOT_FOUND))?;
            let envelope = Arc::new(parse_download(&bytes).ok_or(DECRYPT_ERROR)?.backup);
            keep_download(&account, envelope.clone());
            envelope
        }
    };
    progress(CloudPhase::Decrypting);
    let mut document = match decrypt(envelope.clone(), passphrase).await {
        Ok(document) => document,
        Err(error) => {
            kept_download_failed(&envelope);
            return Err(error);
        }
    };
    progress(CloudPhase::Saving);
    document.backup.id = uuid::Uuid::new_v4().to_string();
    document.backup.created_at = crate::model::now();
    document.backup.profile_count = document.profiles.len();
    let backup = document.backup.clone();
    let path = crate::storage::backup_path(&core.directory, &backup.id)?;
    tokio::task::spawn_blocking(move || crate::storage::write_document(&path, &document))
        .await
        .map_err(|_| "Cannot save the recovered backup.")??;
    discard_download_for(&account.server, &account.device_id);
    Ok(backup)
}

pub async fn delete_cloud_backup(core: &Arc<Core>) -> Result<(), String> {
    let _account_guard = core.auth_gate.lock().await;
    let account = cloud_account(core)?;
    let response = core
        .client
        .delete(account.endpoint.clone())
        .bearer_auth(account.token.as_str())
        .send()
        .await
        .map_err(|_| "Cannot reach the cloud backup server.")?;
    forget_if_unauthorized(core, &account.token, &response)?;
    if !response.status().is_success() {
        return Err(status_error(response.status()));
    }
    discard_download_for(&account.server, &account.device_id);
    Ok(())
}

/// Describes the account's copy before saving or recovering. With `keep`, the downloaded
/// ciphertext stays in memory until `discard_cloud_backup_download` or the next recovery.
#[tauri::command]
pub async fn check_cloud_backup(
    keep: bool,
    state: tauri::State<'_, Arc<Core>>,
) -> Result<Option<CloudBackupStatus>, String> {
    check(state.inner(), keep).await
}

#[tauri::command]
pub async fn save_cloud_backup_with_progress(
    id: String,
    passphrase: String,
    progress: tauri::ipc::Channel<CloudPhase>,
    state: tauri::State<'_, Arc<Core>>,
) -> Result<CloudBackupMetadata, String> {
    save_reporting(state.inner(), &id, passphrase, |phase| {
        let _ = progress.send(phase);
    })
    .await
}

#[tauri::command]
pub async fn recover_cloud_backup(
    passphrase: String,
    progress: tauri::ipc::Channel<CloudPhase>,
    state: tauri::State<'_, Arc<Core>>,
) -> Result<Backup, String> {
    recover(state.inner(), passphrase, |phase| {
        let _ = progress.send(phase);
    })
    .await
}

/// Forgets every downloaded copy, for example when the Recover dialog closes.
#[tauri::command]
pub fn discard_cloud_backup_download() {
    if let Ok(mut kept) = DOWNLOADED.lock() {
        kept.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Backup, Settings};

    fn document() -> BackupDocument {
        BackupDocument {
            format: "traplink-backup".into(),
            version: 1,
            backup: Backup {
                id: uuid::Uuid::new_v4().to_string(),
                name: "Encrypted test".into(),
                created_at: crate::model::now(),
                profile_count: 0,
            },
            settings: Settings::defaults(std::env::temp_dir().display().to_string()),
            profiles: vec![],
        }
    }
    fn passphrase() -> Zeroizing<String> {
        Zeroizing::new("test-only backup passphrase".into())
    }

    #[test]
    fn encrypted_round_trip_and_randomized_envelopes() {
        let source = document();
        let expected = serde_json::to_value(&source).unwrap();
        let first = encrypt_document(source.clone(), passphrase()).unwrap();
        let second = encrypt_document(source, passphrase()).unwrap();
        assert_ne!(first.salt, second.salt);
        assert_ne!(first.nonce, second.nonce);
        assert_ne!(first.ciphertext, second.ciphertext);
        assert!(
            !String::from_utf8(STANDARD.decode(&first.ciphertext).unwrap())
                .unwrap_or_default()
                .contains("Encrypted test")
        );
        let recovered = decrypt_document(&first, passphrase()).unwrap();
        assert_eq!(serde_json::to_value(recovered).unwrap(), expected);
    }

    #[test]
    fn wrong_passphrase_and_tampering_have_the_same_error() {
        let envelope = encrypt_document(document(), passphrase()).unwrap();
        assert_eq!(
            decrypt_document(
                &envelope,
                Zeroizing::new("wrong test-only passphrase".into())
            )
            .err()
            .unwrap(),
            DECRYPT_ERROR
        );
        let mut envelope = encrypt_document(document(), passphrase()).unwrap();
        let mut bytes = STANDARD.decode(&envelope.ciphertext).unwrap();
        bytes[0] ^= 1;
        envelope.ciphertext = STANDARD.encode(bytes);
        assert_eq!(
            decrypt_document(&envelope, passphrase()).err().unwrap(),
            DECRYPT_ERROR
        );
    }

    #[test]
    fn rejects_unknown_versions_short_passphrases_and_oversized_input() {
        assert!(validate_passphrase("too short").is_err());
        assert!(validate_passphrase(&"a".repeat(MAX_PASSPHRASE_BYTES + 1)).is_err());
        let envelope = Envelope {
            version: 2,
            algorithm: "xchacha20poly1305".into(),
            salt: "".into(),
            nonce: "".into(),
            ciphertext: "".into(),
        };
        assert_eq!(
            decrypt_document(&envelope, passphrase()).err().unwrap(),
            DECRYPT_ERROR
        );
        let mut writer = BoundedBuffer {
            bytes: Zeroizing::new(vec![]),
            max: 3,
        };
        writer.write_all(b"abc").unwrap();
        assert!(writer.write_all(b"d").is_err());
        assert_eq!(&*writer.bytes, b"abc");
    }

    #[test]
    fn envelope_serialization_matches_server_checksum_format() {
        let envelope = Envelope {
            version: 1,
            algorithm: "xchacha20poly1305".into(),
            salt: "salt".into(),
            nonce: "nonce".into(),
            ciphertext: "cipher".into(),
        };
        let encoded = serialize_bounded(&envelope, 4096).unwrap();
        assert_eq!(std::str::from_utf8(&encoded).unwrap(), "{\"version\":1,\"algorithm\":\"xchacha20poly1305\",\"salt\":\"salt\",\"nonce\":\"nonce\",\"ciphertext\":\"cipher\"}");
    }

    fn signed_in(core: &Core, server: &str) {
        *core.account.lock().unwrap() = Some(crate::identity::Credential {
            server: server.into(),
            token: "tlk_test-only-device-token".into(),
            device_id: uuid::Uuid::new_v4().to_string(),
            account: crate::model::Account {
                name: "Test".into(),
                email: "test@example.com".into(),
            },
        });
    }

    #[tokio::test]
    async fn unauthorized_cloud_response_forgets_the_rejected_credential() {
        use crate::auth::test_http;
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        let installation = core.data.lock().unwrap().device_id.clone();
        let stub = test_http::serve(vec![test_http::response(
            "401 Unauthorized",
            r#"{"error":"unauthorized","message":"This device must sign in again."}"#,
        )])
        .await;
        signed_in(&core, &stub.base);
        let error = delete_cloud_backup(&core).await.err().unwrap();
        assert!(error.contains("Sign in again"), "{error}");
        assert!(core.account.lock().unwrap().is_none());
        assert!(crate::identity::credential_was_deleted(&installation));
        assert!(core
            .warnings
            .lock()
            .unwrap()
            .iter()
            .any(|warning| warning.contains("expired or was revoked")));
    }

    #[tokio::test]
    async fn forbidden_or_unavailable_cloud_responses_keep_the_credential() {
        use crate::auth::test_http;
        for status in ["403 Forbidden", "503 Service Unavailable"] {
            let directory = tempfile::tempdir().unwrap();
            let core = Core::for_test(directory.path().to_path_buf(), 48372);
            let installation = core.data.lock().unwrap().device_id.clone();
            let stub = test_http::serve(vec![test_http::response(status, "{}")]).await;
            signed_in(&core, &stub.base);
            assert!(delete_cloud_backup(&core).await.is_err());
            assert!(core.account.lock().unwrap().is_some(), "{status}");
            assert!(!crate::identity::credential_was_deleted(&installation));
        }
    }

    fn signed_in_as(core: &Core, server: &str, device_id: &str) {
        signed_in(core, server);
        core.account.lock().unwrap().as_mut().unwrap().device_id = device_id.into();
    }
    /// A server answer for GET /backups/latest. The envelope is only parsed, not decrypted.
    fn latest(backup: serde_json::Value, updated_by: &str) -> String {
        let body = serde_json::json!({
            "backup": backup,
            "updatedAt": "2026-03-01T10:00:00.000Z",
            "sha256": "0".repeat(64),
            "bytes": 1234,
            "updatedBy": updated_by,
        });
        crate::auth::test_http::response("200 OK", &body.to_string())
    }
    fn unread_envelope() -> serde_json::Value {
        serde_json::json!({"version":1,"algorithm":"xchacha20poly1305","salt":"c2FsdA==","nonce":"bm9uY2U=","ciphertext":"Y2lwaGVy"})
    }
    fn phases() -> (Arc<Mutex<Vec<CloudPhase>>>, impl Fn(CloudPhase)) {
        let seen = Arc::new(Mutex::new(vec![]));
        let record = seen.clone();
        (seen, move |phase| record.lock().unwrap().push(phase))
    }

    #[tokio::test]
    async fn recovery_reuses_the_download_after_a_wrong_passphrase() {
        use crate::auth::test_http;
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        let device = uuid::Uuid::new_v4().to_string();
        let envelope = encrypt_document(document(), passphrase()).unwrap();
        let stub = test_http::serve(vec![latest(
            serde_json::to_value(envelope).unwrap(),
            &device,
        )])
        .await;
        signed_in_as(&core, &stub.base, &device);

        let status = check(&core, true).await.unwrap().expect("a copy is saved");
        assert_eq!(
            status,
            CloudBackupStatus {
                updated_at: Some("2026-03-01T10:00:00.000Z".into()),
                bytes: Some(1234),
                from_this_computer: true,
                saved_by: None,
            }
        );
        let (seen, report) = phases();
        let wrong = recover(&core, "wrong test-only passphrase".into(), &report).await;
        assert_eq!(wrong.err().unwrap(), DECRYPT_ERROR);
        let backup = recover(&core, passphrase().as_str().to_owned(), &report)
            .await
            .unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [
                CloudPhase::Decrypting,
                CloudPhase::Decrypting,
                CloudPhase::Saving
            ]
        );
        assert_eq!(
            stub.requests.lock().unwrap().len(),
            1,
            "the copy is downloaded once"
        );
        let saved: BackupDocument = crate::storage::read_document(
            &crate::storage::backup_path(&core.directory, &backup.id).unwrap(),
        )
        .unwrap();
        assert_eq!(saved.backup.name, "Encrypted test");
        assert!(kept_download(&cloud_account(&core).unwrap()).is_none());
    }

    #[tokio::test]
    async fn a_kept_copy_that_fails_twice_is_downloaded_again() {
        use crate::auth::test_http;
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        let device = uuid::Uuid::new_v4().to_string();
        let envelope = |passphrase| {
            let envelope = encrypt_document(document(), passphrase).unwrap();
            latest(serde_json::to_value(envelope).unwrap(), &device)
        };
        // Another computer saves a new copy with a new passphrase after the first download.
        let replaced = Zeroizing::new("a different test-only passphrase".to_string());
        let stub = test_http::serve(vec![envelope(passphrase()), envelope(replaced.clone())]).await;
        signed_in_as(&core, &stub.base, &device);
        check(&core, true).await.unwrap().expect("a copy is saved");
        let (_, report) = phases();
        for _ in 0..KEEP_DOWNLOAD_FAILURES {
            let result = recover(&core, replaced.as_str().to_owned(), &report).await;
            assert_eq!(result.err().unwrap(), DECRYPT_ERROR);
        }
        assert!(kept_download(&cloud_account(&core).unwrap()).is_none());
        recover(&core, replaced.as_str().to_owned(), &report)
            .await
            .unwrap();
        assert_eq!(stub.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn no_saved_copy_is_reported_and_recovery_explains_it() {
        use crate::auth::test_http;
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        let missing = || {
            test_http::response(
                "404 Not Found",
                r#"{"error":"not_found","message":"No cloud backup has been saved for this account."}"#,
            )
        };
        let stub = test_http::serve(vec![missing(), missing()]).await;
        signed_in(&core, &stub.base);
        assert_eq!(check(&core, true).await.unwrap(), None);
        let (seen, report) = phases();
        let error = recover(&core, passphrase().as_str().to_owned(), report)
            .await
            .err()
            .unwrap();
        assert!(error.contains("No cloud backup"), "{error}");
        assert_eq!(*seen.lock().unwrap(), [CloudPhase::Downloading]);
        assert!(core.account.lock().unwrap().is_some());
    }

    #[tokio::test]
    async fn a_copy_from_another_computer_is_named_and_signing_out_drops_the_download() {
        use crate::auth::test_http;
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        let device = uuid::Uuid::new_v4().to_string();
        let other = uuid::Uuid::new_v4().to_string();
        let list = serde_json::json!({
            "devices": [{
                "id": other, "name": "Studio PC", "platform": "windows", "appVersion": "0.1.13",
                "createdAt": "2026-01-02T03:04:05.000Z", "lastSeenAt": "2026-02-02T03:04:05.000Z",
                "expiresAt": "2026-04-02T03:04:05.000Z", "revokedAt": null,
            }],
            "currentDeviceId": device,
        });
        let stub = test_http::serve(vec![
            latest(unread_envelope(), &other),
            test_http::response("200 OK", &list.to_string()),
            test_http::response("200 OK", r#"{"revoked":true}"#),
        ])
        .await;
        signed_in_as(&core, &stub.base, &device);
        let status = check(&core, true).await.unwrap().unwrap();
        assert!(!status.from_this_computer);
        assert_eq!(status.saved_by.as_deref(), Some("Studio PC"));
        let account = cloud_account(&core).unwrap();
        assert!(kept_download(&account).is_some());

        crate::auth::logout(core.clone()).await.unwrap();
        assert!(kept_download(&account).is_none());
        let requests = stub.requests.lock().unwrap();
        assert!(requests[0].starts_with("GET /api/v1/backups/latest "));
        assert!(requests[1].starts_with("GET /api/v1/devices "));
        assert!(requests[2].starts_with(&format!("DELETE /api/v1/devices/{device} ")));
    }

    #[tokio::test]
    async fn a_kept_download_is_used_only_by_the_account_that_downloaded_it() {
        use crate::auth::test_http;
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        let first = uuid::Uuid::new_v4().to_string();
        let stub = test_http::serve(vec![
            latest(unread_envelope(), &first),
            test_http::response("404 Not Found", r#"{"error":"not_found"}"#),
        ])
        .await;
        signed_in_as(&core, &stub.base, &first);
        assert!(check(&core, true).await.unwrap().is_some());
        signed_in_as(&core, &stub.base, &uuid::Uuid::new_v4().to_string());
        let (seen, report) = phases();
        assert!(recover(&core, passphrase().as_str().to_owned(), report)
            .await
            .is_err());
        assert_eq!(*seen.lock().unwrap(), [CloudPhase::Downloading]);
        assert_eq!(stub.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn saving_reports_each_phase_and_checks_the_confirmation() {
        use crate::auth::test_http;
        let directory = tempfile::tempdir().unwrap();
        let core = Core::for_test(directory.path().to_path_buf(), 48372);
        let source = document();
        let id = source.backup.id.clone();
        crate::storage::write_document(
            &crate::storage::backup_path(&core.directory, &id).unwrap(),
            &source,
        )
        .unwrap();
        // The server confirms a different checksum than the one sent.
        let stub = test_http::serve(vec![test_http::response(
            "200 OK",
            &serde_json::json!({"updatedAt":"2026-03-01T10:00:00.000Z","sha256":"0".repeat(64),"bytes":1}).to_string(),
        )])
        .await;
        signed_in(&core, &stub.base);
        let (seen, report) = phases();
        let error = save_reporting(&core, &id, passphrase().as_str().to_owned(), report)
            .await
            .err()
            .unwrap();
        assert_eq!(error, "Invalid cloud backup confirmation.");
        assert_eq!(
            *seen.lock().unwrap(),
            [
                CloudPhase::Encrypting,
                CloudPhase::Uploading,
                CloudPhase::Verifying
            ]
        );
        let requests = stub.requests.lock().unwrap();
        assert!(requests[0].starts_with("PUT /api/v1/backups/latest "));
        assert!(!requests[0].contains("Encrypted test"));
        assert!(!requests[0].contains("test-only backup passphrase"));
    }
}
