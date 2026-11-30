//! Native `.ogpkg` (OG Data Package) multi-table export & smart import format.
//!
//! Container layout (ZIP):
//! - `header.json`: small unencrypted envelope (`format`, `version`, `encrypted`, optional KDF/verifier params)
//! - `manifest.json` (or `manifest.json.enc`): export metadata + ordered table index + row counts + SHA-256 checksums
//! - `tables/<slot>/meta.json[.enc]`: column metadata, PKs, FKs, row count, checksum
//! - `tables/<slot>/ddl.sql[.enc]`: normalized table DDL (optional when `includeStructure` is false)
//! - `tables/<slot>/data.ndjson.zst[.enc]`: Zstd-compressed newline-delimited JSON row arrays
//!
//! When password encryption is enabled, every sensitive entry (including `manifest.json` and all table metadata,
//! DDL, and compressed data) is encrypted with Argon2id key derivation + chunked AES-256-GCM (1 MiB chunks,
//! unique per-chunk nonces, entry-bound AAD, and authenticated final-chunk EOF sentinel), keeping memory bounded
//! even on multi-gigabyte exports.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, Write};
use std::path::Path;
use std::sync::RwLock;

use aes_gcm::{
    aead::{rand_core::RngCore, Aead, KeyInit, OsRng, Payload},
    Aes256Gcm, Nonce,
};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::connection::{task_client_session_id, AppState, PoolKind};
use crate::database_export::{ExportProgress, ExportStatus};
use crate::models::connection::DatabaseType;
use crate::sql::split_sql_statements_for_database;
use crate::transfer::{
    execute_on_pool, execute_read_on_pool, generate_insert_typed_sql_batches,
    keyset_pagination_sql_with_identifier_quote, pagination_sql, qualified_table, quote_identifier, SqlBatchLimits,
};
use crate::types::ColumnInfo;

pub const OGPKG_FORMAT: &str = "ogpkg";
pub const OGPKG_VERSION: u8 = 1;
const ENCRYPTED_STREAM_MAGIC: &[u8; 4] = b"OGE1";
const VERIFIER_PLAINTEXT: &[u8] = b"OGPKG_V1_VERIFIER_OK";
const DEFAULT_CHUNK_SIZE: usize = 1024 * 1024;
const KDF_MEMORY_KIB: u32 = 19 * 1024;
const KDF_ITERATIONS: u32 = 2;
const KDF_PARALLELISM: u32 = 1;
const DEFAULT_EXPORT_BATCH_SIZE: usize = 2_000;
const COPY_FLUSH_ROWS: usize = 10_000;
const COPY_FLUSH_BYTES: usize = 4 * 1024 * 1024;
const INSERT_BATCH_ROWS: usize = 200;

static PACKAGE_EXPORT_CANCELLED: std::sync::LazyLock<RwLock<HashSet<String>>> =
    std::sync::LazyLock::new(|| RwLock::new(HashSet::new()));
static PACKAGE_IMPORT_CANCELLED: std::sync::LazyLock<RwLock<HashSet<String>>> =
    std::sync::LazyLock::new(|| RwLock::new(HashSet::new()));

pub fn og_package_export_client_session_id(export_id: &str) -> String {
    task_client_session_id("ogpkg-export", export_id)
}

pub fn og_package_import_client_session_id(import_id: &str) -> String {
    task_client_session_id("ogpkg-import", import_id)
}

pub async fn set_og_package_export_cancelled(export_id: &str) {
    if let Ok(mut guard) = PACKAGE_EXPORT_CANCELLED.write() {
        guard.insert(export_id.to_string());
    }
}

pub async fn clear_og_package_export_cancelled(export_id: &str) {
    if let Ok(mut guard) = PACKAGE_EXPORT_CANCELLED.write() {
        guard.remove(export_id);
    }
}

fn is_export_cancelled(export_id: &str) -> bool {
    PACKAGE_EXPORT_CANCELLED.read().map(|guard| guard.contains(export_id)).unwrap_or(false)
}

pub async fn set_og_package_import_cancelled(import_id: &str) {
    if let Ok(mut guard) = PACKAGE_IMPORT_CANCELLED.write() {
        guard.insert(import_id.to_string());
    }
}

pub async fn clear_og_package_import_cancelled(import_id: &str) {
    if let Ok(mut guard) = PACKAGE_IMPORT_CANCELLED.write() {
        guard.remove(import_id);
    }
}

fn is_import_cancelled(import_id: &str) -> bool {
    PACKAGE_IMPORT_CANCELLED.read().map(|guard| guard.contains(import_id)).unwrap_or(false)
}

// ============================================================================
// Public Request / Response / Metadata Types
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageHeader {
    pub format: String,
    pub version: u8,
    pub encrypted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<OgPackageEncryptionHeader>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageEncryptionHeader {
    pub kdf: String,
    pub cipher: String,
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
    pub salt: String,
    pub chunk_size: usize,
    pub verifier_nonce: String,
    pub verifier: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageManifest {
    pub format: String,
    pub version: u8,
    pub exported_at: String,
    pub source_database_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_compatibility: Option<String>,
    pub source_database: String,
    pub source_schema: String,
    pub include_structure: bool,
    pub include_data: bool,
    pub total_rows: u64,
    pub tables: Vec<OgPackageManifestTable>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageManifestTable {
    pub slot: String,
    pub table_name: String,
    pub source_schema: String,
    pub row_count: u64,
    pub column_count: usize,
    pub has_structure: bool,
    pub has_data: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_sha256: Option<String>,
    #[serde(default)]
    pub foreign_key_tables: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageColumnMeta {
    pub name: String,
    pub data_type: String,
    pub is_nullable: bool,
    pub is_primary_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column_default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageTableMeta {
    pub table_name: String,
    pub source_schema: String,
    pub columns: Vec<OgPackageColumnMeta>,
    pub primary_keys: Vec<String>,
    #[serde(default)]
    pub foreign_key_tables: Vec<String>,
    pub row_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageExportRequest {
    pub export_id: String,
    pub connection_id: String,
    pub database: String,
    pub schema: String,
    pub file_path: String,
    #[serde(default)]
    pub selected_tables: Vec<String>,
    pub include_structure: bool,
    pub include_data: bool,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub snapshot_session_id: Option<String>,
    #[serde(default)]
    pub batch_size: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageInspectRequest {
    pub file_path: String,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub connection_id: Option<String>,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub target_schema: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageInspectTable {
    pub table_name: String,
    pub source_schema: String,
    pub row_count: u64,
    pub column_count: usize,
    pub has_structure: bool,
    pub has_data: bool,
    pub exists_in_target: bool,
    pub recommended_action: OgPackageTableAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageInspectResult {
    pub encrypted: bool,
    pub locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exported_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_database_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_compatibility: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_compatibility: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_schema: Option<String>,
    pub include_structure: bool,
    pub include_data: bool,
    pub total_rows: u64,
    #[serde(default)]
    pub tables: Vec<OgPackageInspectTable>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OgPackageTableAction {
    Create,
    Append,
    Truncate,
    Recreate,
    Skip,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageImportTablePlan {
    pub table_name: String,
    pub action: OgPackageTableAction,
    #[serde(default = "default_true")]
    pub import_data: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageImportRequest {
    pub import_id: String,
    pub file_path: String,
    #[serde(default)]
    pub password: Option<String>,
    pub connection_id: String,
    pub database: String,
    pub target_schema: String,
    #[serde(default = "default_true")]
    pub create_schema_if_missing: bool,
    #[serde(default)]
    pub on_conflict_do_nothing: bool,
    #[serde(default = "default_true")]
    pub continue_on_error: bool,
    pub tables: Vec<OgPackageImportTablePlan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OgPackageImportPhase {
    Preparing,
    Structure,
    Data,
    PostData,
    Done,
    Error,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageImportTableResult {
    pub table_name: String,
    pub action: OgPackageTableAction,
    pub structure_created: bool,
    pub rows_imported: u64,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OgPackageImportProgress {
    pub import_id: String,
    pub phase: OgPackageImportPhase,
    pub current_table: String,
    pub table_index: usize,
    pub total_tables: usize,
    pub rows_imported: u64,
    pub total_rows: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub table_results: Vec<OgPackageImportTableResult>,
}

// ============================================================================
// Streaming Chunked AES-256-GCM + Argon2id Encryption Helpers
// ============================================================================

struct PackageCrypto {
    key: [u8; 32],
    chunk_size: usize,
}

impl PackageCrypto {
    fn create(passphrase: &str) -> Result<(Self, OgPackageEncryptionHeader), String> {
        let mut salt = [0u8; 16];
        let mut verifier_nonce = [0u8; 12];
        OsRng.fill_bytes(&mut salt);
        OsRng.fill_bytes(&mut verifier_nonce);
        let key = derive_package_key(passphrase, &salt, KDF_MEMORY_KIB, KDF_ITERATIONS, KDF_PARALLELISM)?;
        let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?;
        let verifier = cipher
            .encrypt(Nonce::from_slice(&verifier_nonce), Payload { msg: VERIFIER_PLAINTEXT, aad: b"ogpkg:verifier" })
            .map_err(|e| format!("Failed to create encryption verifier: {e}"))?;
        let b64 = base64::engine::general_purpose::STANDARD;
        let header = OgPackageEncryptionHeader {
            kdf: "argon2id".to_string(),
            cipher: "aes-256-gcm-chunked".to_string(),
            memory_kib: KDF_MEMORY_KIB,
            iterations: KDF_ITERATIONS,
            parallelism: KDF_PARALLELISM,
            salt: b64.encode(salt),
            chunk_size: DEFAULT_CHUNK_SIZE,
            verifier_nonce: b64.encode(verifier_nonce),
            verifier: b64.encode(verifier),
        };
        Ok((Self { key, chunk_size: DEFAULT_CHUNK_SIZE }, header))
    }

    fn unlock(passphrase: &str, header: &OgPackageEncryptionHeader) -> Result<Self, String> {
        if header.kdf != "argon2id" || header.cipher != "aes-256-gcm-chunked" {
            return Err("Unsupported package encryption format".to_string());
        }
        if header.chunk_size == 0 || header.chunk_size > 16 * 1024 * 1024 {
            return Err("Invalid package encryption chunk size".to_string());
        }
        let b64 = base64::engine::general_purpose::STANDARD;
        let salt = b64.decode(&header.salt).map_err(|e| format!("Invalid package salt: {e}"))?;
        let verifier_nonce = b64.decode(&header.verifier_nonce).map_err(|e| format!("Invalid verifier nonce: {e}"))?;
        let verifier = b64.decode(&header.verifier).map_err(|e| format!("Invalid verifier: {e}"))?;
        if verifier_nonce.len() != 12 {
            return Err("Invalid verifier nonce length".to_string());
        }
        let key = derive_package_key(passphrase, &salt, header.memory_kib, header.iterations, header.parallelism)?;
        let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?;
        let plaintext = cipher
            .decrypt(Nonce::from_slice(&verifier_nonce), Payload { msg: &verifier, aad: b"ogpkg:verifier" })
            .map_err(|_| "INVALID_PASSWORD".to_string())?;
        if plaintext.as_slice() != VERIFIER_PLAINTEXT {
            return Err("INVALID_PASSWORD".to_string());
        }
        Ok(Self { key, chunk_size: header.chunk_size })
    }

    fn cipher(&self) -> Result<Aes256Gcm, String> {
        Aes256Gcm::new_from_slice(&self.key).map_err(|e| e.to_string())
    }
}

fn derive_package_key(
    passphrase: &str,
    salt: &[u8],
    memory_kib: u32,
    iterations: u32,
    parallelism: u32,
) -> Result<[u8; 32], String> {
    let params = Params::new(memory_kib, iterations, parallelism, Some(32)).map_err(|e| e.to_string())?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = [0u8; 32];
    argon2.hash_password_into(passphrase.as_bytes(), salt, &mut key).map_err(|e| e.to_string())?;
    Ok(key)
}

fn chunk_nonce(base_nonce: &[u8; 12], chunk_index: u64) -> [u8; 12] {
    let mut nonce = *base_nonce;
    let index_bytes = chunk_index.to_le_bytes();
    for i in 0..8 {
        nonce[4 + i] ^= index_bytes[i];
    }
    nonce
}

fn chunk_aad(entry_path: &str, chunk_index: u64, is_final: bool) -> Vec<u8> {
    let mut aad = Vec::with_capacity(entry_path.len() + 10);
    aad.extend_from_slice(entry_path.as_bytes());
    aad.push(b':');
    aad.extend_from_slice(&chunk_index.to_le_bytes());
    aad.push(u8::from(is_final));
    aad
}

struct ChunkedEncryptWriter<W: Write> {
    inner: W,
    cipher: Aes256Gcm,
    entry_path: String,
    base_nonce: [u8; 12],
    chunk_size: usize,
    chunk_index: u64,
    buf: Vec<u8>,
    header_written: bool,
    finished: bool,
}

impl<W: Write> ChunkedEncryptWriter<W> {
    fn new(inner: W, crypto: &PackageCrypto, entry_path: String) -> Result<Self, String> {
        let mut base_nonce = [0u8; 12];
        OsRng.fill_bytes(&mut base_nonce);
        Ok(Self {
            inner,
            cipher: crypto.cipher()?,
            entry_path,
            base_nonce,
            chunk_size: crypto.chunk_size,
            chunk_index: 0,
            buf: Vec::with_capacity(crypto.chunk_size),
            header_written: false,
            finished: false,
        })
    }

    fn ensure_header(&mut self) -> std::io::Result<()> {
        if !self.header_written {
            self.inner.write_all(ENCRYPTED_STREAM_MAGIC)?;
            self.inner.write_all(&self.base_nonce)?;
            self.header_written = true;
        }
        Ok(())
    }

    fn flush_chunk(&mut self, is_final: bool) -> std::io::Result<()> {
        self.ensure_header()?;
        let nonce = chunk_nonce(&self.base_nonce, self.chunk_index);
        let aad = chunk_aad(&self.entry_path, self.chunk_index, is_final);
        let ciphertext = self
            .cipher
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: &self.buf, aad: &aad })
            .map_err(|e| std::io::Error::other(format!("Encryption failed: {e}")))?;
        let len =
            u32::try_from(ciphertext.len()).map_err(|_| std::io::Error::other("Encrypted chunk exceeds u32 length"))?;
        self.inner.write_all(&len.to_le_bytes())?;
        self.inner.write_all(&ciphertext)?;
        self.buf.clear();
        self.chunk_index += 1;
        Ok(())
    }

    fn finish(mut self) -> std::io::Result<W> {
        if !self.finished {
            self.flush_chunk(true)?;
            self.inner.write_all(&0u32.to_le_bytes())?;
            self.inner.flush()?;
            self.finished = true;
        }
        Ok(self.inner)
    }
}

impl<W: Write> Write for ChunkedEncryptWriter<W> {
    fn write(&mut self, mut input: &[u8]) -> std::io::Result<usize> {
        let total = input.len();
        while !input.is_empty() {
            let space = self.chunk_size - self.buf.len();
            let take = space.min(input.len());
            self.buf.extend_from_slice(&input[..take]);
            input = &input[take..];
            // Only flush when strictly full AND more bytes remain, so the last chunk can be tagged is_final = true in finish().
            if self.buf.len() == self.chunk_size && !input.is_empty() {
                self.flush_chunk(false)?;
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Clean reader that caches the peeked next-chunk length so multi-chunk streams authenticate `is_final` cleanly.
struct StreamingChunkDecryptReader<R: Read> {
    inner: R,
    cipher: Aes256Gcm,
    entry_path: String,
    base_nonce: [u8; 12],
    max_ciphertext_len: usize,
    chunk_index: u64,
    peeked_len: Option<u32>,
    plain_buf: Vec<u8>,
    plain_pos: usize,
    eof: bool,
}

impl<R: Read> StreamingChunkDecryptReader<R> {
    fn new(mut inner: R, crypto: &PackageCrypto, entry_path: String) -> Result<Self, String> {
        let mut magic = [0u8; 4];
        inner.read_exact(&mut magic).map_err(|e| format!("Failed to read encrypted entry header: {e}"))?;
        if &magic != ENCRYPTED_STREAM_MAGIC {
            return Err("Invalid encrypted entry magic header".to_string());
        }
        let mut base_nonce = [0u8; 12];
        inner.read_exact(&mut base_nonce).map_err(|e| format!("Failed to read encrypted entry nonce: {e}"))?;
        Ok(Self {
            inner,
            cipher: crypto.cipher()?,
            entry_path,
            base_nonce,
            max_ciphertext_len: crypto.chunk_size + 16,
            chunk_index: 0,
            peeked_len: None,
            plain_buf: Vec::new(),
            plain_pos: 0,
            eof: false,
        })
    }

    fn read_u32_le(&mut self) -> std::io::Result<u32> {
        let mut bytes = [0u8; 4];
        self.inner.read_exact(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn fill_next_chunk(&mut self) -> std::io::Result<()> {
        let len = match self.peeked_len.take() {
            Some(v) => v as usize,
            None => self.read_u32_le()? as usize,
        };
        if len == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Unexpected EOF before authenticated final chunk",
            ));
        }
        if len > self.max_ciphertext_len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Encrypted chunk exceeds maximum allowed size",
            ));
        }
        let mut ciphertext = vec![0u8; len];
        self.inner.read_exact(&mut ciphertext)?;

        let next_len = self.read_u32_le()?;
        let is_final = next_len == 0;
        if !is_final {
            self.peeked_len = Some(next_len);
        }

        let nonce = chunk_nonce(&self.base_nonce, self.chunk_index);
        let aad = chunk_aad(&self.entry_path, self.chunk_index, is_final);
        let plaintext =
            self.cipher.decrypt(Nonce::from_slice(&nonce), Payload { msg: &ciphertext, aad: &aad }).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "Package decryption or integrity check failed")
            })?;

        self.chunk_index += 1;
        self.plain_buf = plaintext;
        self.plain_pos = 0;

        if is_final {
            self.eof = true;
            let mut trailing = [0u8; 1];
            if self.inner.read(&mut trailing)? > 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Unexpected trailing bytes after encrypted entry",
                ));
            }
        }
        Ok(())
    }
}

impl<R: Read> Read for StreamingChunkDecryptReader<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.plain_pos < self.plain_buf.len() {
                let avail = &self.plain_buf[self.plain_pos..];
                let take = avail.len().min(out.len());
                out[..take].copy_from_slice(&avail[..take]);
                self.plain_pos += take;
                return Ok(take);
            }
            if self.eof {
                return Ok(0);
            }
            self.fill_next_chunk()?;
        }
    }
}

struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, hasher: Sha256::new() }
    }

    fn finish(self) -> (W, String) {
        let digest = self.hasher.finalize();
        let hex = digest.iter().map(|b| format!("{b:02x}")).collect::<String>();
        (self.inner, hex)
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct HashingReader<R: Read> {
    inner: R,
    hasher: Sha256,
    expected_hex: Option<String>,
    verified: bool,
}

impl<R: Read> HashingReader<R> {
    fn new(inner: R, expected_hex: Option<String>) -> Self {
        Self { inner, hasher: Sha256::new(), expected_hex, verified: false }
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
            return Ok(n);
        }
        if !self.verified {
            self.verified = true;
            if let Some(expected) = &self.expected_hex {
                let actual: String = self.hasher.clone().finalize().iter().map(|b| format!("{b:02x}")).collect();
                if !actual.eq_ignore_ascii_case(expected) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Data checksum mismatch (expected {expected}, got {actual})"),
                    ));
                }
            }
        }
        Ok(0)
    }
}

fn entry_name(base: &str, encrypted: bool) -> String {
    if encrypted {
        format!("{base}.enc")
    } else {
        base.to_string()
    }
}

fn write_package_bytes<W: Write + Seek>(
    zip: &mut ZipWriter<W>,
    base_path: &str,
    data: &[u8],
    crypto: Option<&PackageCrypto>,
) -> Result<(), String> {
    let path = entry_name(base_path, crypto.is_some());
    let method = if crypto.is_some() { CompressionMethod::Stored } else { CompressionMethod::Deflated };
    let options = SimpleFileOptions::default().compression_method(method);
    zip.start_file(&path, options).map_err(|e| format!("Failed to start package entry {path}: {e}"))?;
    if let Some(crypto) = crypto {
        let mut writer = ChunkedEncryptWriter::new(&mut *zip, crypto, path.clone())?;
        writer.write_all(data).map_err(|e| format!("Failed to encrypt entry {path}: {e}"))?;
        writer.finish().map_err(|e| format!("Failed to finalize encrypted entry {path}: {e}"))?;
    } else {
        zip.write_all(data).map_err(|e| format!("Failed to write entry {path}: {e}"))?;
    }
    Ok(())
}

fn read_package_bytes<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    base_path: &str,
    crypto: Option<&PackageCrypto>,
) -> Result<Vec<u8>, String> {
    let path = entry_name(base_path, crypto.is_some());
    let file = archive.by_name(&path).map_err(|e| format!("Missing package entry '{path}': {e}"))?;
    let mut out = Vec::new();
    if let Some(crypto) = crypto {
        let mut reader = StreamingChunkDecryptReader::new(file, crypto, path)?;
        reader.read_to_end(&mut out).map_err(|e| format!("Failed to decrypt package entry: {e}"))?;
    } else {
        let mut reader = file;
        reader.read_to_end(&mut out).map_err(|e| format!("Failed to read package entry: {e}"))?;
    }
    Ok(out)
}

fn read_package_header<R: Read + Seek>(archive: &mut ZipArchive<R>) -> Result<OgPackageHeader, String> {
    let mut file =
        archive.by_name("header.json").map_err(|_| "Not a valid .ogpkg file (missing header.json)".to_string())?;
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|e| format!("Failed to read header.json: {e}"))?;
    let header: OgPackageHeader =
        serde_json::from_str(&text).map_err(|e| format!("Invalid .ogpkg header.json: {e}"))?;
    if header.format != OGPKG_FORMAT {
        return Err(format!("Unsupported package format '{}'", header.format));
    }
    if header.version != OGPKG_VERSION {
        return Err(format!("Unsupported .ogpkg version {}", header.version));
    }
    Ok(header)
}

// ============================================================================
// DDL Splitting, Cross-Schema Rewriting, Dependency Sorting & Value Formatting
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitTableDdl {
    pub pre_data: Vec<String>,
    pub post_data: Vec<String>,
}

/// Splits a table's full DDL script into pre-data (sequences, table creation, comments)
/// and post-data (secondary indexes, foreign key constraints, triggers) statements.
pub fn split_table_ddl_phases(ddl: &str, db_type: DatabaseType) -> SplitTableDdl {
    let statements = split_sql_statements_for_database(ddl, db_type);
    let mut pre_data = Vec::new();
    let mut post_data = Vec::new();
    for raw in statements {
        let trimmed = raw.trim().trim_end_matches(';').trim();
        if trimmed.is_empty() {
            continue;
        }
        let normalized = strip_leading_sql_comments(trimmed).to_ascii_uppercase();
        let is_post_data = normalized.starts_with("CREATE INDEX ")
            || normalized.starts_with("CREATE UNIQUE INDEX ")
            || normalized.starts_with("CREATE TRIGGER ")
            || normalized.starts_with("CREATE OR REPLACE TRIGGER ")
            || (normalized.starts_with("ALTER TABLE ") && normalized.contains("FOREIGN KEY"));
        if is_post_data {
            post_data.push(trimmed.to_string());
        } else {
            pre_data.push(trimmed.to_string());
        }
    }
    SplitTableDdl { pre_data, post_data }
}

fn strip_leading_sql_comments(sql: &str) -> &str {
    let mut rest = sql.trim_start();
    loop {
        if let Some(after) = rest.strip_prefix("--") {
            match after.find('\n') {
                Some(idx) => rest = after[idx + 1..].trim_start(),
                None => return "",
            }
        } else if let Some(after) = rest.strip_prefix("/*") {
            match after.find("*/") {
                Some(idx) => rest = after[idx + 2..].trim_start(),
                None => return "",
            }
        } else {
            return rest;
        }
    }
}

/// Lexically rewrites `source_schema.` qualifiers (both bare and double-quoted) to `target_schema.`
/// while leaving string literals and SQL comments untouched.
pub fn rewrite_ddl_schema(ddl: &str, source_schema: &str, target_schema: &str, db_type: DatabaseType) -> String {
    let source = source_schema.trim();
    let target = target_schema.trim();
    if source.is_empty() || target.is_empty() || source == target {
        return ddl.to_string();
    }
    let replacement = quote_identifier(target, &db_type);
    let bytes = ddl.as_bytes();
    let mut out = String::with_capacity(ddl.len() + 32);
    let mut i = 0;

    while i < bytes.len() {
        // Line comment
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            let start = i;
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push_str(&ddl[start..i]);
            continue;
        }
        // Block comment
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push_str(&ddl[start..i]);
            continue;
        }
        // Single-quoted string literal
        if bytes[i] == b'\'' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    i += 1;
                    if i < bytes.len() && bytes[i] == b'\'' {
                        i += 1;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            out.push_str(&ddl[start..i]);
            continue;
        }
        // Double-quoted identifier
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            let mut ident = String::new();
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    i += 1;
                    if i < bytes.len() && bytes[i] == b'"' {
                        ident.push('"');
                        i += 1;
                        continue;
                    }
                    break;
                }
                let ch = ddl[i..].chars().next().unwrap();
                ident.push(ch);
                i += ch.len_utf8();
            }
            if ident == source && i < bytes.len() && bytes[i] == b'.' {
                out.push_str(&replacement);
            } else {
                out.push_str(&ddl[start..i]);
            }
            continue;
        }
        // Bare identifier
        let ch = ddl[i..].chars().next().unwrap();
        if ch.is_alphabetic() || ch == '_' {
            let start = i;
            i += ch.len_utf8();
            while i < bytes.len() {
                let next = ddl[i..].chars().next().unwrap();
                if next.is_alphanumeric() || next == '_' || next == '$' {
                    i += next.len_utf8();
                } else {
                    break;
                }
            }
            let token = &ddl[start..i];
            let preceded_by_dot = out.ends_with('.');
            if !preceded_by_dot && token.eq_ignore_ascii_case(source) && i < bytes.len() && bytes[i] == b'.' {
                out.push_str(&replacement);
            } else {
                out.push_str(token);
            }
            continue;
        }
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Topologically orders tables so parent tables referenced by foreign keys are created/loaded first.
/// Cycles are broken deterministically in original input order.
pub fn order_tables_by_foreign_keys(tables: &[OgPackageManifestTable]) -> Vec<&OgPackageManifestTable> {
    let mut name_to_idx: HashMap<String, usize> = HashMap::new();
    for (idx, table) in tables.iter().enumerate() {
        name_to_idx.insert(table.table_name.to_ascii_lowercase(), idx);
    }

    let n = tables.len();
    let mut in_degree = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];

    for (idx, table) in tables.iter().enumerate() {
        let mut seen_parents = HashSet::new();
        for parent in &table.foreign_key_tables {
            if let Some(&parent_idx) = name_to_idx.get(&parent.to_ascii_lowercase()) {
                if parent_idx != idx && seen_parents.insert(parent_idx) {
                    dependents[parent_idx].push(idx);
                    in_degree[idx] += 1;
                }
            }
        }
    }

    let mut queue: VecDeque<usize> =
        in_degree.iter().enumerate().filter_map(|(idx, &deg)| (deg == 0).then_some(idx)).collect();
    let mut ordered_indices = Vec::with_capacity(n);
    let mut visited = vec![false; n];

    while let Some(idx) = queue.pop_front() {
        if visited[idx] {
            continue;
        }
        visited[idx] = true;
        ordered_indices.push(idx);
        for &child in &dependents[idx] {
            in_degree[child] = in_degree[child].saturating_sub(1);
            if in_degree[child] == 0 {
                queue.push_back(child);
            }
        }
    }

    for (idx, &was_visited) in visited.iter().enumerate() {
        if !was_visited {
            ordered_indices.push(idx);
        }
    }

    ordered_indices.into_iter().map(|idx| &tables[idx]).collect()
}

fn copy_compatible_column_type(data_type: Option<&str>) -> bool {
    let Some(raw) = data_type else {
        return true;
    };
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    if lower.ends_with("[]") || lower.starts_with('_') || lower.contains("array") {
        return false;
    }
    if lower.contains("bytea")
        || lower.contains("blob")
        || lower.contains("raw")
        || lower.contains("geometry")
        || lower.contains("geography")
        || lower.contains("tsvector")
        || lower.contains("tsquery")
        || lower.contains("xml")
    {
        return false;
    }
    true
}

fn format_postgres_copy_text_cell(value: &Value) -> Result<String, String> {
    match value {
        Value::Null => Ok("\\N".to_string()),
        Value::Bool(b) => Ok(if *b { "t" } else { "f" }.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        Value::String(s) => {
            if s.contains('\0') {
                return Err("COPY text format does not support NUL bytes".to_string());
            }
            let mut escaped = String::with_capacity(s.len());
            for ch in s.chars() {
                match ch {
                    '\\' => escaped.push_str("\\\\"),
                    '\t' => escaped.push_str("\\t"),
                    '\n' => escaped.push_str("\\n"),
                    '\r' => escaped.push_str("\\r"),
                    _ => escaped.push(ch),
                }
            }
            Ok(escaped)
        }
        Value::Array(_) | Value::Object(_) => {
            let serialized = serde_json::to_string(value).map_err(|e| e.to_string())?;
            format_postgres_copy_text_cell(&Value::String(serialized))
        }
    }
}

fn append_copy_text_row(buf: &mut Vec<u8>, row: &[Value], source_indices: &[usize]) -> Result<(), String> {
    for (col_idx, &src_idx) in source_indices.iter().enumerate() {
        if col_idx > 0 {
            buf.push(b'\t');
        }
        let val = row.get(src_idx).unwrap_or(&Value::Null);
        let cell = format_postgres_copy_text_cell(val)?;
        buf.extend_from_slice(cell.as_bytes());
    }
    buf.push(b'\n');
    Ok(())
}

fn slot_dir_name(index: usize, table_name: &str, encrypted: bool) -> String {
    if encrypted {
        format!("tables/{index:04}")
    } else {
        let safe: String = table_name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
            .take(48)
            .collect();
        format!("tables/{index:04}_{safe}")
    }
}

fn database_type_label(db_type: DatabaseType) -> &'static str {
    match db_type {
        DatabaseType::Postgres => "postgres",
        DatabaseType::OpenGauss => "opengauss",
        DatabaseType::Jdbc => "jdbc",
    }
}

fn select_columns_sql(columns: &[String], table: &str, schema: &str, db_type: &DatabaseType) -> String {
    let col_list = columns.iter().map(|c| quote_identifier(c, db_type)).collect::<Vec<_>>().join(", ");
    let full_table = qualified_table(table, schema, db_type, None);
    format!("SELECT {col_list} FROM {full_table}")
}

fn align_source_to_target_columns(
    source_columns: &[OgPackageColumnMeta],
    target_columns: &[ColumnInfo],
) -> (Vec<usize>, Vec<String>, Vec<Option<String>>) {
    let mut target_exact: HashMap<&str, &ColumnInfo> = HashMap::new();
    let mut target_lower: HashMap<String, &ColumnInfo> = HashMap::new();
    for col in target_columns {
        target_exact.insert(col.name.as_str(), col);
        target_lower.entry(col.name.to_ascii_lowercase()).or_insert(col);
    }

    let mut source_indices = Vec::new();
    let mut mapped_names = Vec::new();
    let mut mapped_types = Vec::new();

    for (idx, src) in source_columns.iter().enumerate() {
        let target = target_exact
            .get(src.name.as_str())
            .copied()
            .or_else(|| target_lower.get(&src.name.to_ascii_lowercase()).copied());
        if let Some(target_col) = target {
            source_indices.push(idx);
            mapped_names.push(target_col.name.clone());
            mapped_types.push(Some(target_col.data_type.clone()));
        }
    }

    (source_indices, mapped_names, mapped_types)
}

async fn resolve_connection_db_type(state: &AppState, connection_id: &str) -> DatabaseType {
    let configs = state.configs.read().await;
    configs.get(connection_id).map(|c| c.db_type).unwrap_or(DatabaseType::OpenGauss)
}

async fn detect_compatibility_mode(state: &AppState, connection_id: &str, database: &str) -> Option<String> {
    let info = state.connection_database_info(connection_id, Some(database)).await.ok().flatten();
    info.and_then(|i| i.sql_compatibility)
}

// ============================================================================
// Core Export Implementation
// ============================================================================

pub async fn export_og_package_core<F>(
    state: &AppState,
    request: &OgPackageExportRequest,
    mut on_progress: F,
) -> Result<(), String>
where
    F: FnMut(ExportProgress) + Send,
{
    if !request.include_structure && !request.include_data {
        return Err("Select at least structure or data to export.".to_string());
    }
    let db_type = resolve_connection_db_type(state, &request.connection_id).await;
    let source_compatibility = detect_compatibility_mode(state, &request.connection_id, &request.database).await;

    let password = request.password.as_deref().map(str::trim).filter(|p| !p.is_empty());
    let (crypto, encryption_header) = match password {
        Some(pass) => {
            let (c, h) = PackageCrypto::create(pass)?;
            (Some(c), Some(h))
        }
        None => (None, None),
    };

    on_progress(ExportProgress {
        export_id: request.export_id.clone(),
        current_object: String::new(),
        object_index: 0,
        total_objects: 0,
        rows_exported: 0,
        total_rows: None,
        status: ExportStatus::Running,
        error: None,
        preparing: true,
    });

    let all_tables = crate::schema::list_tables_core(
        state,
        &request.connection_id,
        &request.database,
        &request.schema,
        None,
        None,
        None,
        None,
        None,
    )
    .await?;

    let selected_set: HashSet<String> = request.selected_tables.iter().cloned().collect();
    let table_names: Vec<String> = all_tables
        .into_iter()
        .filter(|t| {
            let kind = t.table_type.to_ascii_uppercase();
            !kind.contains("VIEW")
        })
        .map(|t| t.name)
        .filter(|name| selected_set.is_empty() || selected_set.contains(name))
        .collect();

    if table_names.is_empty() {
        return Err("No tables selected for export.".to_string());
    }

    let client_session_id = og_package_export_client_session_id(&request.export_id);
    let pool_key = state
        .get_or_create_pool_for_session(&request.connection_id, Some(&request.database), Some(&client_session_id))
        .await?;

    let out_path = Path::new(&request.file_path);
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create output directory: {e}"))?;
        }
    }
    let tmp_path = out_path.with_extension("ogpkg.part");
    let export_result = write_og_package_archive(
        state,
        request,
        &tmp_path,
        &pool_key,
        db_type,
        source_compatibility,
        &table_names,
        crypto.as_ref(),
        encryption_header,
        &mut on_progress,
    )
    .await;

    match export_result {
        Ok(None) => {
            let _ = std::fs::remove_file(&tmp_path);
            Ok(())
        }
        Ok(Some((total_objects, total_rows_exported))) => {
            if out_path.exists() {
                let _ = std::fs::remove_file(out_path);
            }
            std::fs::rename(&tmp_path, out_path).map_err(|e| format!("Failed to finalize package file: {e}"))?;
            on_progress(ExportProgress {
                export_id: request.export_id.clone(),
                current_object: String::new(),
                object_index: total_objects,
                total_objects,
                rows_exported: total_rows_exported,
                total_rows: Some(total_rows_exported),
                status: ExportStatus::Done,
                error: None,
                preparing: false,
            });
            Ok(())
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn write_og_package_archive<F>(
    state: &AppState,
    request: &OgPackageExportRequest,
    tmp_path: &Path,
    pool_key: &str,
    db_type: DatabaseType,
    source_compatibility: Option<String>,
    table_names: &[String],
    crypto: Option<&PackageCrypto>,
    encryption_header: Option<OgPackageEncryptionHeader>,
    on_progress: &mut F,
) -> Result<Option<(usize, u64)>, String>
where
    F: FnMut(ExportProgress) + Send,
{
    let file = File::create(tmp_path).map_err(|e| format!("Failed to create package file: {e}"))?;
    let mut zip = ZipWriter::new(BufWriter::new(file));

    // 1. Write unencrypted envelope header.json
    let header = OgPackageHeader {
        format: OGPKG_FORMAT.to_string(),
        version: OGPKG_VERSION,
        encrypted: crypto.is_some(),
        encryption: encryption_header,
    };
    let header_bytes = serde_json::to_vec_pretty(&header).map_err(|e| e.to_string())?;
    zip.start_file("header.json", SimpleFileOptions::default().compression_method(CompressionMethod::Deflated))
        .map_err(|e| format!("Failed to write header.json: {e}"))?;
    zip.write_all(&header_bytes).map_err(|e| format!("Failed to write header.json: {e}"))?;

    let total_objects = table_names.len();
    let batch_size = request.batch_size.unwrap_or(DEFAULT_EXPORT_BATCH_SIZE).clamp(100, 20_000);
    let mut manifest_tables = Vec::with_capacity(total_objects);
    let mut total_rows_exported = 0u64;

    // 2. Export each table's DDL, metadata, and compressed data stream
    for (idx, table_name) in table_names.iter().enumerate() {
        if is_export_cancelled(&request.export_id) {
            on_progress(ExportProgress {
                export_id: request.export_id.clone(),
                current_object: table_name.clone(),
                object_index: idx,
                total_objects,
                rows_exported: total_rows_exported,
                total_rows: None,
                status: ExportStatus::Cancelled,
                error: None,
                preparing: false,
            });
            return Ok(None);
        }

        on_progress(ExportProgress {
            export_id: request.export_id.clone(),
            current_object: table_name.clone(),
            object_index: idx,
            total_objects,
            rows_exported: total_rows_exported,
            total_rows: None,
            status: ExportStatus::Running,
            error: None,
            preparing: false,
        });

        let slot = slot_dir_name(idx, table_name, crypto.is_some());
        let columns = crate::schema::get_columns_core(
            state,
            &request.connection_id,
            &request.database,
            &request.schema,
            table_name,
        )
        .await
        .map_err(|e| format!("Failed to read columns for table '{table_name}': {e}"))?;

        let foreign_key_tables = query_table_fk_targets(state, pool_key, &request.schema, table_name).await;

        let col_metas: Vec<OgPackageColumnMeta> = columns
            .iter()
            .map(|c| OgPackageColumnMeta {
                name: c.name.clone(),
                data_type: c.data_type.clone(),
                is_nullable: c.is_nullable,
                is_primary_key: c.is_primary_key,
                column_default: c.column_default.clone(),
                extra: c.extra.clone(),
            })
            .collect();
        let primary_keys: Vec<String> = columns.iter().filter(|c| c.is_primary_key).map(|c| c.name.clone()).collect();

        // Structure DDL
        let mut has_structure = false;
        if request.include_structure {
            let ddl = crate::schema::get_table_ddl_core(
                state,
                &request.connection_id,
                &request.database,
                &request.schema,
                table_name,
                None,
            )
            .await
            .map_err(|e| format!("Failed to export DDL for table '{table_name}': {e}"))?;
            write_package_bytes(&mut zip, &format!("{slot}/ddl.sql"), ddl.as_bytes(), crypto)?;
            has_structure = true;
        }

        // Data stream (NDJSON -> Zstd -> SHA-256 -> optional ChunkedEncryptWriter -> Zip)
        let mut table_rows = 0u64;
        let mut data_sha256: Option<String> = None;
        let has_data = request.include_data && !columns.is_empty();
        if has_data {
            let col_names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
            let (rows_written, sha_hex, cancelled) = stream_table_data_into_zip(
                state,
                request,
                &mut zip,
                &format!("{slot}/data.ndjson.zst"),
                crypto,
                pool_key,
                &db_type,
                table_name,
                &col_names,
                &primary_keys,
                batch_size,
                idx,
                total_objects,
                &mut total_rows_exported,
                on_progress,
            )
            .await?;
            if cancelled {
                return Ok(None);
            }
            table_rows = rows_written;
            data_sha256 = Some(sha_hex);
        }

        let meta = OgPackageTableMeta {
            table_name: table_name.clone(),
            source_schema: request.schema.clone(),
            columns: col_metas,
            primary_keys,
            foreign_key_tables: foreign_key_tables.clone(),
            row_count: table_rows,
            data_sha256: data_sha256.clone(),
        };
        let meta_bytes = serde_json::to_vec(&meta).map_err(|e| e.to_string())?;
        write_package_bytes(&mut zip, &format!("{slot}/meta.json"), &meta_bytes, crypto)?;

        manifest_tables.push(OgPackageManifestTable {
            slot,
            table_name: table_name.clone(),
            source_schema: request.schema.clone(),
            row_count: table_rows,
            column_count: columns.len(),
            has_structure,
            has_data,
            data_sha256,
            foreign_key_tables,
        });
    }

    // 3. Write manifest.json[.enc] last with exact row counts & hashes
    let manifest = OgPackageManifest {
        format: OGPKG_FORMAT.to_string(),
        version: OGPKG_VERSION,
        exported_at: Utc::now().to_rfc3339(),
        source_database_type: database_type_label(db_type).to_string(),
        source_compatibility,
        source_database: request.database.clone(),
        source_schema: request.schema.clone(),
        include_structure: request.include_structure,
        include_data: request.include_data,
        total_rows: total_rows_exported,
        tables: manifest_tables,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    write_package_bytes(&mut zip, "manifest.json", &manifest_bytes, crypto)?;

    zip.finish().map_err(|e| format!("Failed to finalize ZIP archive: {e}"))?;

    Ok(Some((total_objects, total_rows_exported)))
}

async fn query_table_fk_targets(state: &AppState, pool_key: &str, schema: &str, table: &str) -> Vec<String> {
    let pg_pool = {
        let connections = state.connections.read().await;
        match connections.get(pool_key) {
            Some(PoolKind::Postgres(p)) => Some(p.clone()),
            _ => None,
        }
    };
    let Some(pool) = pg_pool else {
        return Vec::new();
    };
    match crate::db::postgres::list_foreign_keys(&pool, schema, table).await {
        Ok(fks) => {
            let mut targets = Vec::new();
            let mut seen = HashSet::new();
            for fk in fks {
                if !fk.ref_table.is_empty() && seen.insert(fk.ref_table.clone()) {
                    targets.push(fk.ref_table);
                }
            }
            targets
        }
        Err(_) => Vec::new(),
    }
}

enum PackageDataSink<'a, W: Write + Seek> {
    Plain(HashingWriter<&'a mut ZipWriter<W>>),
    Encrypted(Box<HashingWriter<ChunkedEncryptWriter<&'a mut ZipWriter<W>>>>),
}

impl<W: Write + Seek> Write for PackageDataSink<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(w) => w.write(buf),
            Self::Encrypted(w) => w.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(w) => w.flush(),
            Self::Encrypted(w) => w.flush(),
        }
    }
}

impl<W: Write + Seek> PackageDataSink<'_, W> {
    fn finish(self) -> Result<String, String> {
        match self {
            Self::Plain(hw) => {
                let (_zip, hex) = hw.finish();
                Ok(hex)
            }
            Self::Encrypted(hw) => {
                let (enc, hex) = hw.finish();
                enc.finish().map_err(|e| format!("Failed to finish encrypted data stream: {e}"))?;
                Ok(hex)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_table_data_into_zip<W: Write + Seek + Send, F>(
    state: &AppState,
    request: &OgPackageExportRequest,
    zip: &mut ZipWriter<W>,
    base_entry_path: &str,
    crypto: Option<&PackageCrypto>,
    pool_key: &str,
    db_type: &DatabaseType,
    table_name: &str,
    col_names: &[String],
    primary_keys: &[String],
    batch_size: usize,
    object_index: usize,
    total_objects: usize,
    total_rows_exported: &mut u64,
    on_progress: &mut F,
) -> Result<(u64, String, bool), String>
where
    F: FnMut(ExportProgress) + Send,
{
    let path = entry_name(base_entry_path, crypto.is_some());
    // Stored in ZIP because content is already Zstd-compressed (and optionally encrypted).
    zip.start_file(&path, SimpleFileOptions::default().compression_method(CompressionMethod::Stored))
        .map_err(|e| format!("Failed to start data entry '{path}': {e}"))?;

    let sink = match crypto {
        Some(c) => {
            PackageDataSink::Encrypted(Box::new(HashingWriter::new(ChunkedEncryptWriter::new(zip, c, path.clone())?)))
        }
        None => PackageDataSink::Plain(HashingWriter::new(zip)),
    };
    let mut zstd_encoder =
        zstd::stream::write::Encoder::new(sink, 3).map_err(|e| format!("Failed to initialize zstd encoder: {e}"))?;

    let mut table_rows = 0u64;
    let mut cancelled = false;

    if let Some(snapshot_session_id) = request.snapshot_session_id.as_deref() {
        let sql = select_columns_sql(col_names, table_name, &request.schema, db_type);
        let stream_res =
            crate::query::stream_rows_in_manual_transaction(state, snapshot_session_id, &sql, batch_size, |rows| {
                if is_export_cancelled(&request.export_id) {
                    cancelled = true;
                    return Err("Export cancelled".to_string());
                }
                write_ndjson_rows(&mut zstd_encoder, &rows)?;
                table_rows += rows.len() as u64;
                *total_rows_exported += rows.len() as u64;
                on_progress(ExportProgress {
                    export_id: request.export_id.clone(),
                    current_object: table_name.to_string(),
                    object_index,
                    total_objects,
                    rows_exported: *total_rows_exported,
                    total_rows: None,
                    status: ExportStatus::Running,
                    error: None,
                    preparing: false,
                });
                Ok(())
            })
            .await;
        if let Err(err) = stream_res {
            if cancelled || err.contains("cancelled") {
                on_progress(ExportProgress {
                    export_id: request.export_id.clone(),
                    current_object: table_name.to_string(),
                    object_index,
                    total_objects,
                    rows_exported: *total_rows_exported,
                    total_rows: None,
                    status: ExportStatus::Cancelled,
                    error: None,
                    preparing: false,
                });
                return Ok((table_rows, String::new(), true));
            }
            return Err(err);
        }
    } else {
        let pk_indices: Vec<usize> =
            primary_keys.iter().filter_map(|pk| col_names.iter().position(|c| c == pk)).collect();
        let use_keyset = !primary_keys.is_empty() && pk_indices.len() == primary_keys.len();
        let mut last_pk_values: Vec<Value> = Vec::new();
        let mut offset = 0u64;

        loop {
            if is_export_cancelled(&request.export_id) {
                on_progress(ExportProgress {
                    export_id: request.export_id.clone(),
                    current_object: table_name.to_string(),
                    object_index,
                    total_objects,
                    rows_exported: *total_rows_exported,
                    total_rows: None,
                    status: ExportStatus::Cancelled,
                    error: None,
                    preparing: false,
                });
                return Ok((table_rows, String::new(), true));
            }

            let sql = if use_keyset {
                keyset_pagination_sql_with_identifier_quote(
                    col_names,
                    table_name,
                    &request.schema,
                    db_type,
                    primary_keys,
                    &last_pk_values,
                    batch_size,
                    None,
                )
            } else {
                pagination_sql(col_names, table_name, &request.schema, db_type, offset, batch_size)
            };

            let result = execute_read_on_pool(state, pool_key, &sql)
                .await
                .map_err(|e| format!("Failed to read rows from table '{table_name}': {e}"))?;
            let count = result.rows.len();
            if count == 0 {
                break;
            }
            write_ndjson_rows(&mut zstd_encoder, &result.rows)?;
            table_rows += count as u64;
            *total_rows_exported += count as u64;

            if use_keyset {
                if let Some(last_row) = result.rows.last() {
                    last_pk_values = pk_indices.iter().map(|&i| last_row[i].clone()).collect();
                }
            } else {
                offset += count as u64;
            }

            on_progress(ExportProgress {
                export_id: request.export_id.clone(),
                current_object: table_name.to_string(),
                object_index,
                total_objects,
                rows_exported: *total_rows_exported,
                total_rows: None,
                status: ExportStatus::Running,
                error: None,
                preparing: false,
            });

            if count < batch_size {
                break;
            }
        }
    }

    let finished_sink = zstd_encoder.finish().map_err(|e| format!("Failed to finish zstd stream: {e}"))?;
    let sha_hex = finished_sink.finish()?;
    Ok((table_rows, sha_hex, false))
}

fn write_ndjson_rows<W: Write>(writer: &mut W, rows: &[Vec<Value>]) -> Result<(), String> {
    for row in rows {
        serde_json::to_writer(&mut *writer, row).map_err(|e| format!("Failed to serialize row: {e}"))?;
        writer.write_all(b"\n").map_err(|e| format!("Failed to write row delimiter: {e}"))?;
    }
    Ok(())
}

// ============================================================================
// Core Inspect Implementation
// ============================================================================

pub async fn inspect_og_package_core(
    state: &AppState,
    request: &OgPackageInspectRequest,
) -> Result<OgPackageInspectResult, String> {
    let file = File::open(&request.file_path).map_err(|e| format!("Failed to open package file: {e}"))?;
    let mut archive = ZipArchive::new(BufReader::new(file)).map_err(|e| format!("Invalid .ogpkg archive: {e}"))?;
    let header = read_package_header(&mut archive)?;

    let crypto = if header.encrypted {
        let Some(enc_header) = header.encryption.as_ref() else {
            return Err("Encrypted package is missing encryption parameters".to_string());
        };
        let password = request.password.as_deref().map(str::trim).filter(|p| !p.is_empty());
        match password {
            None => {
                return Ok(OgPackageInspectResult {
                    encrypted: true,
                    locked: true,
                    exported_at: None,
                    source_database_type: None,
                    source_compatibility: None,
                    target_compatibility: None,
                    source_database: None,
                    source_schema: None,
                    include_structure: false,
                    include_data: false,
                    total_rows: 0,
                    tables: Vec::new(),
                });
            }
            Some(pass) => Some(PackageCrypto::unlock(pass, enc_header)?),
        }
    } else {
        None
    };

    let manifest_bytes = read_package_bytes(&mut archive, "manifest.json", crypto.as_ref())?;
    let manifest: OgPackageManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|e| format!("Invalid package manifest.json: {e}"))?;

    // Check which tables already exist in target database/schema if target context is supplied.
    let mut target_table_set: HashSet<String> = HashSet::new();
    let mut target_compatibility: Option<String> = None;
    if let (Some(conn_id), Some(db), Some(schema)) = (
        request.connection_id.as_deref().filter(|s| !s.trim().is_empty()),
        request.database.as_deref().filter(|s| !s.trim().is_empty()),
        request.target_schema.as_deref().filter(|s| !s.trim().is_empty()),
    ) {
        if let Ok(existing_tables) =
            crate::schema::list_tables_core(state, conn_id, db, schema, None, None, None, None, None).await
        {
            for t in existing_tables {
                target_table_set.insert(t.name.to_ascii_lowercase());
            }
        }
        target_compatibility = detect_compatibility_mode(state, conn_id, db).await;
    }

    let tables = manifest
        .tables
        .iter()
        .map(|t| {
            let exists = target_table_set.contains(&t.table_name.to_ascii_lowercase());
            let recommended_action = if !exists {
                if t.has_structure {
                    OgPackageTableAction::Create
                } else {
                    OgPackageTableAction::Skip
                }
            } else {
                OgPackageTableAction::Append
            };
            OgPackageInspectTable {
                table_name: t.table_name.clone(),
                source_schema: t.source_schema.clone(),
                row_count: t.row_count,
                column_count: t.column_count,
                has_structure: t.has_structure,
                has_data: t.has_data,
                exists_in_target: exists,
                recommended_action,
            }
        })
        .collect();

    Ok(OgPackageInspectResult {
        encrypted: header.encrypted,
        locked: false,
        exported_at: Some(manifest.exported_at),
        source_database_type: Some(manifest.source_database_type),
        source_compatibility: manifest.source_compatibility,
        target_compatibility,
        source_database: Some(manifest.source_database),
        source_schema: Some(manifest.source_schema),
        include_structure: manifest.include_structure,
        include_data: manifest.include_data,
        total_rows: manifest.total_rows,
        tables,
    })
}

// ============================================================================
// Core Smart Import Implementation
// ============================================================================

pub async fn import_og_package_core<F>(
    state: &AppState,
    request: &OgPackageImportRequest,
    mut on_progress: F,
) -> Result<OgPackageImportProgress, String>
where
    F: FnMut(OgPackageImportProgress) + Send,
{
    let db_type = resolve_connection_db_type(state, &request.connection_id).await;
    let file = File::open(&request.file_path).map_err(|e| format!("Failed to open package file: {e}"))?;
    let mut archive = ZipArchive::new(BufReader::new(file)).map_err(|e| format!("Invalid .ogpkg archive: {e}"))?;
    let header = read_package_header(&mut archive)?;

    let crypto = if header.encrypted {
        let enc_header = header
            .encryption
            .as_ref()
            .ok_or_else(|| "Encrypted package is missing encryption parameters".to_string())?;
        let pass = request
            .password
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| "INVALID_PASSWORD".to_string())?;
        Some(PackageCrypto::unlock(pass, enc_header)?)
    } else {
        None
    };

    let manifest_bytes = read_package_bytes(&mut archive, "manifest.json", crypto.as_ref())?;
    let manifest: OgPackageManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|e| format!("Invalid package manifest.json: {e}"))?;

    let plan_by_table: HashMap<String, &OgPackageImportTablePlan> =
        request.tables.iter().map(|p| (p.table_name.to_ascii_lowercase(), p)).collect();

    let ordered_tables = order_tables_by_foreign_keys(&manifest.tables);
    let active_tables: Vec<(&OgPackageManifestTable, &OgPackageImportTablePlan)> = ordered_tables
        .into_iter()
        .filter_map(|t| {
            let plan = plan_by_table.get(&t.table_name.to_ascii_lowercase()).copied()?;
            if plan.action == OgPackageTableAction::Skip {
                return None;
            }
            Some((t, plan))
        })
        .collect();

    let total_tables = active_tables.len();
    let total_rows: u64 =
        active_tables.iter().map(|(t, plan)| if plan.import_data && t.has_data { t.row_count } else { 0 }).sum();

    let mut progress = OgPackageImportProgress {
        import_id: request.import_id.clone(),
        phase: OgPackageImportPhase::Preparing,
        current_table: String::new(),
        table_index: 0,
        total_tables,
        rows_imported: 0,
        total_rows,
        error: None,
        table_results: Vec::new(),
    };
    on_progress(progress.clone());

    let client_session_id = og_package_import_client_session_id(&request.import_id);
    let pool_key = state
        .get_or_create_pool_for_session(&request.connection_id, Some(&request.database), Some(&client_session_id))
        .await?;

    // Ensure target schema exists if requested.
    if request.create_schema_if_missing && !request.target_schema.trim().is_empty() {
        let create_schema_sql =
            format!("CREATE SCHEMA IF NOT EXISTS {};", quote_identifier(request.target_schema.trim(), &db_type));
        let _ = execute_on_pool(state, &pool_key, &create_schema_sql).await;
    }

    // Re-check live target tables right before importing so decisions are always accurate.
    let existing_tables: HashSet<String> = crate::schema::list_tables_core(
        state,
        &request.connection_id,
        &request.database,
        &request.target_schema,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|t| t.name.to_ascii_lowercase())
    .collect();

    let mut results: Vec<OgPackageImportTableResult> = active_tables
        .iter()
        .map(|(t, plan)| OgPackageImportTableResult {
            table_name: t.table_name.clone(),
            action: plan.action,
            structure_created: false,
            rows_imported: 0,
            status: "pending".to_string(),
            error: None,
        })
        .collect();
    let mut deferred_post_data: Vec<(usize, String, Vec<String>)> = Vec::new();
    let mut failed_indices: HashSet<usize> = HashSet::new();

    // Phase 1: Structure (create missing / recreate / truncate)
    progress.phase = OgPackageImportPhase::Structure;
    for (idx, (table, plan)) in active_tables.iter().enumerate() {
        if is_import_cancelled(&request.import_id) {
            progress.phase = OgPackageImportPhase::Cancelled;
            progress.table_results = results;
            on_progress(progress.clone());
            return Ok(progress);
        }

        progress.current_table = table.table_name.clone();
        progress.table_index = idx;
        on_progress(progress.clone());

        let exists = existing_tables.contains(&table.table_name.to_ascii_lowercase());
        let need_create = match plan.action {
            OgPackageTableAction::Create => !exists,
            OgPackageTableAction::Recreate => true,
            OgPackageTableAction::Append | OgPackageTableAction::Truncate | OgPackageTableAction::Skip => false,
        };

        let step_result: Result<(), String> = async {
            if plan.action == OgPackageTableAction::Recreate && exists {
                let full = qualified_table(&table.table_name, &request.target_schema, &db_type, None);
                execute_on_pool(state, &pool_key, &format!("DROP TABLE IF EXISTS {full} CASCADE")).await?;
            }

            if need_create {
                if !table.has_structure {
                    return Err(format!("Package has no DDL structure for table '{}'", table.table_name));
                }
                let ddl_bytes = read_package_bytes(&mut archive, &format!("{}/ddl.sql", table.slot), crypto.as_ref())?;
                let raw_ddl = String::from_utf8(ddl_bytes)
                    .map_err(|e| format!("Invalid UTF-8 DDL for '{}': {e}", table.table_name))?;
                let rewritten = rewrite_ddl_schema(&raw_ddl, &table.source_schema, &request.target_schema, db_type);
                let split = split_table_ddl_phases(&rewritten, db_type);

                let set_path =
                    format!("SET search_path TO {}, public", quote_identifier(&request.target_schema, &db_type));
                let _ = execute_on_pool(state, &pool_key, &set_path).await;

                for stmt in &split.pre_data {
                    execute_on_pool(state, &pool_key, stmt)
                        .await
                        .map_err(|e| format!("DDL error for '{}': {e}", table.table_name))?;
                }
                results[idx].structure_created = true;
                if !split.post_data.is_empty() {
                    deferred_post_data.push((idx, table.table_name.clone(), split.post_data));
                }
            } else if plan.action == OgPackageTableAction::Truncate && exists {
                let full = qualified_table(&table.table_name, &request.target_schema, &db_type, None);
                execute_on_pool(state, &pool_key, &format!("TRUNCATE TABLE {full}")).await?;
            }
            Ok(())
        }
        .await;

        if let Err(err) = step_result {
            results[idx].status = "error".to_string();
            results[idx].error = Some(err.clone());
            failed_indices.insert(idx);
            if !request.continue_on_error {
                progress.phase = OgPackageImportPhase::Error;
                progress.error = Some(err);
                progress.table_results = results;
                on_progress(progress.clone());
                return Ok(progress);
            }
        }
    }

    // Phase 2: Streaming Data Import
    progress.phase = OgPackageImportPhase::Data;
    for (idx, (table, plan)) in active_tables.iter().enumerate() {
        if failed_indices.contains(&idx) {
            continue;
        }
        if is_import_cancelled(&request.import_id) {
            progress.phase = OgPackageImportPhase::Cancelled;
            progress.table_results = results;
            on_progress(progress.clone());
            return Ok(progress);
        }

        progress.current_table = table.table_name.clone();
        progress.table_index = idx;
        on_progress(progress.clone());

        if !plan.import_data || !table.has_data || table.row_count == 0 {
            results[idx].status = "success".to_string();
            continue;
        }

        let data_result = import_single_table_data(
            state,
            request,
            &mut archive,
            crypto.as_ref(),
            &pool_key,
            db_type,
            table,
            &mut progress,
            &mut on_progress,
        )
        .await;

        match data_result {
            Ok((rows_imported, cancelled)) => {
                results[idx].rows_imported = rows_imported;
                if cancelled {
                    results[idx].status = "cancelled".to_string();
                    progress.phase = OgPackageImportPhase::Cancelled;
                    progress.table_results = results;
                    on_progress(progress.clone());
                    return Ok(progress);
                }
                results[idx].status = "success".to_string();
            }
            Err(err) => {
                results[idx].status = "error".to_string();
                results[idx].error = Some(err.clone());
                failed_indices.insert(idx);
                if !request.continue_on_error {
                    progress.phase = OgPackageImportPhase::Error;
                    progress.error = Some(err);
                    progress.table_results = results;
                    on_progress(progress.clone());
                    return Ok(progress);
                }
            }
        }
    }

    // Phase 3: Post-data indexes, foreign keys, triggers, and serial sequence sync
    progress.phase = OgPackageImportPhase::PostData;
    for (idx, table_name, statements) in deferred_post_data {
        if failed_indices.contains(&idx) {
            continue;
        }
        if is_import_cancelled(&request.import_id) {
            progress.phase = OgPackageImportPhase::Cancelled;
            progress.table_results = results;
            on_progress(progress.clone());
            return Ok(progress);
        }
        progress.current_table = table_name.clone();
        progress.table_index = idx;
        on_progress(progress.clone());

        for stmt in &statements {
            if let Err(err) = execute_on_pool(state, &pool_key, stmt).await {
                results[idx].status = "error".to_string();
                results[idx].error = Some(format!("Post-data DDL error for '{table_name}': {err}"));
                failed_indices.insert(idx);
                if !request.continue_on_error {
                    progress.phase = OgPackageImportPhase::Error;
                    progress.error = results[idx].error.clone();
                    progress.table_results = results;
                    on_progress(progress.clone());
                    return Ok(progress);
                }
                break;
            }
        }
    }

    // Best-effort sequence sync for tables that received rows
    for (idx, (table, _plan)) in active_tables.iter().enumerate() {
        if !failed_indices.contains(&idx) && results[idx].rows_imported > 0 {
            sync_table_sequences_best_effort(state, &pool_key, &request.target_schema, &table.table_name, &db_type)
                .await;
        }
    }

    progress.table_index = total_tables;
    progress.current_table.clear();
    progress.table_results = results;
    if failed_indices.is_empty() {
        progress.phase = OgPackageImportPhase::Done;
    } else if failed_indices.len() == total_tables {
        progress.phase = OgPackageImportPhase::Error;
        progress.error = progress
            .table_results
            .iter()
            .find_map(|r| r.error.clone())
            .or_else(|| Some("All tables failed to import.".to_string()));
    } else {
        // Partial success still finishes Done with per-table error details visible in UI.
        progress.phase = OgPackageImportPhase::Done;
    }
    on_progress(progress.clone());
    Ok(progress)
}

#[allow(clippy::too_many_arguments)]
async fn import_single_table_data<R: Read + Seek + Send, F>(
    state: &AppState,
    request: &OgPackageImportRequest,
    archive: &mut ZipArchive<R>,
    crypto: Option<&PackageCrypto>,
    pool_key: &str,
    db_type: DatabaseType,
    table: &OgPackageManifestTable,
    progress: &mut OgPackageImportProgress,
    on_progress: &mut F,
) -> Result<(u64, bool), String>
where
    F: FnMut(OgPackageImportProgress) + Send,
{
    let meta_bytes = read_package_bytes(archive, &format!("{}/meta.json", table.slot), crypto)?;
    let meta: OgPackageTableMeta = serde_json::from_slice(&meta_bytes)
        .map_err(|e| format!("Invalid table metadata for '{}': {e}", table.table_name))?;

    let target_columns = crate::schema::get_columns_core(
        state,
        &request.connection_id,
        &request.database,
        &request.target_schema,
        &table.table_name,
    )
    .await
    .map_err(|e| format!("Failed to read target columns for '{}': {e}", table.table_name))?;

    let (source_indices, mapped_names, mapped_types) = align_source_to_target_columns(&meta.columns, &target_columns);
    if mapped_names.is_empty() {
        return Err(format!("No matching columns found in target table '{}'", table.table_name));
    }

    let pg_pool = {
        let connections = state.connections.read().await;
        match connections.get(pool_key) {
            Some(PoolKind::Postgres(p)) => Some(p.clone()),
            _ => None,
        }
    };
    let mut use_copy = pg_pool.is_some()
        && !request.on_conflict_do_nothing
        && mapped_types.iter().all(|dt| copy_compatible_column_type(dt.as_deref()));

    let full_table = qualified_table(&table.table_name, &request.target_schema, &db_type, None);
    let col_list = mapped_names.iter().map(|c| quote_identifier(c, &db_type)).collect::<Vec<_>>().join(", ");
    let copy_sql = format!("COPY {full_table} ({col_list}) FROM STDIN WITH (FORMAT text)");

    let data_entry_path = entry_name(&format!("{}/data.ndjson.zst", table.slot), crypto.is_some());
    let zip_file =
        archive.by_name(&data_entry_path).map_err(|e| format!("Missing data entry '{data_entry_path}': {e}"))?;

    let expected_sha = meta.data_sha256.clone().or_else(|| table.data_sha256.clone());
    let reader: Box<dyn Read + Send> = match crypto {
        Some(c) => {
            let dec = StreamingChunkDecryptReader::new(zip_file, c, data_entry_path)?;
            Box::new(HashingReader::new(dec, expected_sha))
        }
        None => Box::new(HashingReader::new(zip_file, expected_sha)),
    };
    let zstd_decoder =
        zstd::stream::read::Decoder::new(reader).map_err(|e| format!("Failed to open zstd stream: {e}"))?;
    let lines = BufReader::new(zstd_decoder).lines();

    let mut table_rows_imported = 0u64;
    let mut copy_buf = Vec::with_capacity(64 * 1024);
    let mut copy_pending_rows: Vec<Vec<Value>> = Vec::new();
    let mut insert_batch: Vec<Vec<Value>> = Vec::with_capacity(INSERT_BATCH_ROWS);
    let mut prefer_opengauss_duplicate_key = false;

    for line_res in lines {
        if is_import_cancelled(&request.import_id) {
            return Ok((table_rows_imported, true));
        }
        let line = line_res.map_err(|e| format!("Failed to read package data for '{}': {e}", table.table_name))?;
        if line.trim().is_empty() {
            continue;
        }
        let raw_row: Vec<Value> =
            serde_json::from_str(&line).map_err(|e| format!("Corrupted data row in '{}': {e}", table.table_name))?;

        if use_copy {
            match append_copy_text_row(&mut copy_buf, &raw_row, &source_indices) {
                Ok(()) => {
                    copy_pending_rows.push(project_row(&raw_row, &source_indices));
                    if copy_pending_rows.len() >= COPY_FLUSH_ROWS || copy_buf.len() >= COPY_FLUSH_BYTES {
                        let batch_count = copy_pending_rows.len() as u64;
                        match crate::db::postgres::copy_in(pg_pool.as_ref().unwrap(), &copy_sql, &copy_buf).await {
                            Ok(_) => {
                                table_rows_imported += batch_count;
                                progress.rows_imported += batch_count;
                                copy_buf.clear();
                                copy_pending_rows.clear();
                                on_progress(progress.clone());
                            }
                            Err(copy_err) if table_rows_imported == 0 => {
                                // First batch COPY rejected (e.g. type coercion or server restriction): fall back cleanly to typed INSERT.
                                log::debug!("ogpkg COPY fallback to INSERT for '{}': {}", table.table_name, copy_err);
                                use_copy = false;
                                copy_buf.clear();
                                flush_insert_rows(
                                    state,
                                    pool_key,
                                    &mapped_names,
                                    &mapped_types,
                                    &copy_pending_rows,
                                    &table.table_name,
                                    &request.target_schema,
                                    &db_type,
                                    request.on_conflict_do_nothing,
                                    &mut prefer_opengauss_duplicate_key,
                                )
                                .await?;
                                table_rows_imported += batch_count;
                                progress.rows_imported += batch_count;
                                copy_pending_rows.clear();
                                on_progress(progress.clone());
                            }
                            Err(copy_err) => {
                                return Err(format!("COPY import failed for '{}': {copy_err}", table.table_name));
                            }
                        }
                    }
                }
                Err(_) => {
                    // Row contains NUL or COPY-incompatible value: switch to INSERT and flush buffered rows.
                    use_copy = false;
                    copy_buf.clear();
                    copy_pending_rows.push(project_row(&raw_row, &source_indices));
                    let batch_count = copy_pending_rows.len() as u64;
                    flush_insert_rows(
                        state,
                        pool_key,
                        &mapped_names,
                        &mapped_types,
                        &copy_pending_rows,
                        &table.table_name,
                        &request.target_schema,
                        &db_type,
                        request.on_conflict_do_nothing,
                        &mut prefer_opengauss_duplicate_key,
                    )
                    .await?;
                    table_rows_imported += batch_count;
                    progress.rows_imported += batch_count;
                    copy_pending_rows.clear();
                    on_progress(progress.clone());
                }
            }
        } else {
            insert_batch.push(project_row(&raw_row, &source_indices));
            if insert_batch.len() >= INSERT_BATCH_ROWS {
                let batch_count = insert_batch.len() as u64;
                flush_insert_rows(
                    state,
                    pool_key,
                    &mapped_names,
                    &mapped_types,
                    &insert_batch,
                    &table.table_name,
                    &request.target_schema,
                    &db_type,
                    request.on_conflict_do_nothing,
                    &mut prefer_opengauss_duplicate_key,
                )
                .await?;
                table_rows_imported += batch_count;
                progress.rows_imported += batch_count;
                insert_batch.clear();
                on_progress(progress.clone());
            }
        }
    }

    // Flush remaining buffered rows
    if use_copy && !copy_pending_rows.is_empty() {
        let batch_count = copy_pending_rows.len() as u64;
        match crate::db::postgres::copy_in(pg_pool.as_ref().unwrap(), &copy_sql, &copy_buf).await {
            Ok(_) => {
                table_rows_imported += batch_count;
                progress.rows_imported += batch_count;
                on_progress(progress.clone());
            }
            Err(copy_err) if table_rows_imported == 0 => {
                log::debug!("ogpkg final COPY fallback to INSERT for '{}': {}", table.table_name, copy_err);
                flush_insert_rows(
                    state,
                    pool_key,
                    &mapped_names,
                    &mapped_types,
                    &copy_pending_rows,
                    &table.table_name,
                    &request.target_schema,
                    &db_type,
                    request.on_conflict_do_nothing,
                    &mut prefer_opengauss_duplicate_key,
                )
                .await?;
                table_rows_imported += batch_count;
                progress.rows_imported += batch_count;
                on_progress(progress.clone());
            }
            Err(copy_err) => {
                return Err(format!("COPY import failed for '{}': {copy_err}", table.table_name));
            }
        }
    } else if !insert_batch.is_empty() {
        let batch_count = insert_batch.len() as u64;
        flush_insert_rows(
            state,
            pool_key,
            &mapped_names,
            &mapped_types,
            &insert_batch,
            &table.table_name,
            &request.target_schema,
            &db_type,
            request.on_conflict_do_nothing,
            &mut prefer_opengauss_duplicate_key,
        )
        .await?;
        table_rows_imported += batch_count;
        progress.rows_imported += batch_count;
        on_progress(progress.clone());
    }

    Ok((table_rows_imported, false))
}

fn project_row(raw_row: &[Value], source_indices: &[usize]) -> Vec<Value> {
    source_indices.iter().map(|&idx| raw_row.get(idx).cloned().unwrap_or(Value::Null)).collect()
}

#[allow(clippy::too_many_arguments)]
async fn flush_insert_rows(
    state: &AppState,
    pool_key: &str,
    columns: &[String],
    column_types: &[Option<String>],
    rows: &[Vec<Value>],
    table: &str,
    schema: &str,
    db_type: &DatabaseType,
    on_conflict_do_nothing: bool,
    prefer_opengauss_duplicate_key: &mut bool,
) -> Result<(), String> {
    if rows.is_empty() {
        return Ok(());
    }
    let batches = generate_insert_typed_sql_batches(
        columns,
        column_types,
        rows,
        table,
        schema,
        db_type,
        None,
        SqlBatchLimits::for_database(db_type, 200),
    )?;
    for (sql, _) in batches {
        if !on_conflict_do_nothing {
            execute_on_pool(state, pool_key, &sql).await?;
            continue;
        }
        let base = sql.trim_end().trim_end_matches(';');
        if *prefer_opengauss_duplicate_key {
            let stmt = format!("{base} ON DUPLICATE KEY UPDATE NOTHING");
            execute_on_pool(state, pool_key, &stmt).await?;
            continue;
        }
        let pg_stmt = format!("{base} ON CONFLICT DO NOTHING");
        match execute_on_pool(state, pool_key, &pg_stmt).await {
            Ok(_) => {}
            Err(err) if *db_type == DatabaseType::OpenGauss => {
                // openGauss A/B compatibility modes use ON DUPLICATE KEY UPDATE NOTHING.
                let og_stmt = format!("{base} ON DUPLICATE KEY UPDATE NOTHING");
                if execute_on_pool(state, pool_key, &og_stmt).await.is_ok() {
                    *prefer_opengauss_duplicate_key = true;
                } else {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

async fn sync_table_sequences_best_effort(
    state: &AppState,
    pool_key: &str,
    schema: &str,
    table: &str,
    db_type: &DatabaseType,
) {
    if !matches!(*db_type, DatabaseType::Postgres | DatabaseType::OpenGauss) {
        return;
    }
    let schema_lit = schema.replace('\'', "''");
    let table_lit = table.replace('\'', "''");
    let discover_sql = format!(
        "SELECT a.attname, pg_get_serial_sequence(quote_ident('{schema_lit}') || '.' || quote_ident('{table_lit}'), a.attname) AS seq_name \
         FROM pg_catalog.pg_attribute a \
         JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = '{schema_lit}' AND c.relname = '{table_lit}' \
           AND a.attnum > 0 AND NOT a.attisdropped"
    );
    let Ok(res) = execute_read_on_pool(state, pool_key, &discover_sql).await else {
        return;
    };
    let full_table = qualified_table(table, schema, db_type, None);
    for row in res.rows {
        let Some(col_name) = row.first().and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(seq_name) = row.get(1).and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let qcol = quote_identifier(col_name, db_type);
        let seq_lit = seq_name.replace('\'', "''");
        let sync_sql = format!(
            "SELECT setval('{seq_lit}', COALESCE((SELECT MAX({qcol}) FROM {full_table}), 1), (SELECT MAX({qcol}) IS NOT NULL FROM {full_table}))"
        );
        let _ = execute_read_on_pool(state, pool_key, &sync_sql).await;
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn build_synthetic_package(password: Option<&str>) -> Vec<u8> {
        let (crypto, enc_header) = match password {
            Some(pass) => {
                let (c, h) = PackageCrypto::create(pass).unwrap();
                (Some(c), Some(h))
            }
            None => (None, None),
        };
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let header = OgPackageHeader {
                format: OGPKG_FORMAT.to_string(),
                version: OGPKG_VERSION,
                encrypted: crypto.is_some(),
                encryption: enc_header,
            };
            zip.start_file("header.json", SimpleFileOptions::default().compression_method(CompressionMethod::Deflated))
                .unwrap();
            zip.write_all(&serde_json::to_vec(&header).unwrap()).unwrap();

            let slot = slot_dir_name(0, "orders", crypto.is_some());
            write_package_bytes(
                &mut zip,
                &format!("{slot}/ddl.sql"),
                b"CREATE TABLE yi_app.orders (id int PRIMARY KEY, note text);\nCREATE INDEX idx_orders_note ON yi_app.orders(note);",
                crypto.as_ref(),
            )
            .unwrap();

            let data_path = entry_name(&format!("{slot}/data.ndjson.zst"), crypto.is_some());
            zip.start_file(&data_path, SimpleFileOptions::default().compression_method(CompressionMethod::Stored))
                .unwrap();
            let sink = match crypto.as_ref() {
                Some(c) => PackageDataSink::Encrypted(Box::new(HashingWriter::new(
                    ChunkedEncryptWriter::new(&mut zip, c, data_path).unwrap(),
                ))),
                None => PackageDataSink::Plain(HashingWriter::new(&mut zip)),
            };
            let mut encoder = zstd::stream::write::Encoder::new(sink, 3).unwrap();
            let rows =
                vec![vec![Value::from(1), Value::from("hello\tworld\nline2")], vec![Value::from(2), Value::Null]];
            write_ndjson_rows(&mut encoder, &rows).unwrap();
            let sha_hex = encoder.finish().unwrap().finish().unwrap();

            let meta = OgPackageTableMeta {
                table_name: "orders".to_string(),
                source_schema: "yi_app".to_string(),
                columns: vec![
                    OgPackageColumnMeta {
                        name: "id".to_string(),
                        data_type: "integer".to_string(),
                        is_nullable: false,
                        is_primary_key: true,
                        column_default: None,
                        extra: None,
                    },
                    OgPackageColumnMeta {
                        name: "note".to_string(),
                        data_type: "text".to_string(),
                        is_nullable: true,
                        is_primary_key: false,
                        column_default: None,
                        extra: None,
                    },
                ],
                primary_keys: vec!["id".to_string()],
                foreign_key_tables: vec![],
                row_count: 2,
                data_sha256: Some(sha_hex.clone()),
            };
            write_package_bytes(
                &mut zip,
                &format!("{slot}/meta.json"),
                &serde_json::to_vec(&meta).unwrap(),
                crypto.as_ref(),
            )
            .unwrap();

            let manifest = OgPackageManifest {
                format: OGPKG_FORMAT.to_string(),
                version: OGPKG_VERSION,
                exported_at: "2026-11-30T11:00:00Z".to_string(),
                source_database_type: "opengauss".to_string(),
                source_compatibility: Some("A".to_string()),
                source_database: "tygl_pg".to_string(),
                source_schema: "yi_app".to_string(),
                include_structure: true,
                include_data: true,
                total_rows: 2,
                tables: vec![OgPackageManifestTable {
                    slot,
                    table_name: "orders".to_string(),
                    source_schema: "yi_app".to_string(),
                    row_count: 2,
                    column_count: 2,
                    has_structure: true,
                    has_data: true,
                    data_sha256: Some(sha_hex),
                    foreign_key_tables: vec![],
                }],
            };
            write_package_bytes(&mut zip, "manifest.json", &serde_json::to_vec(&manifest).unwrap(), crypto.as_ref())
                .unwrap();
            zip.finish().unwrap();
        }
        cursor.into_inner()
    }

    #[test]
    fn plain_and_encrypted_package_roundtrip_and_password_verification() {
        // Plain roundtrip
        let plain_bytes = build_synthetic_package(None);
        let mut archive = ZipArchive::new(Cursor::new(plain_bytes)).unwrap();
        let header = read_package_header(&mut archive).unwrap();
        assert!(!header.encrypted);
        let manifest: OgPackageManifest =
            serde_json::from_slice(&read_package_bytes(&mut archive, "manifest.json", None).unwrap()).unwrap();
        assert_eq!(manifest.tables.len(), 1);
        assert_eq!(manifest.tables[0].table_name, "orders");

        // Encrypted roundtrip + anonymous entry names + wrong password rejection
        let enc_bytes = build_synthetic_package(Some("S3cur3#Pass!"));
        let mut enc_archive = ZipArchive::new(Cursor::new(enc_bytes)).unwrap();
        // Table name must not leak into ZIP directory when encrypted
        let entry_names: Vec<String> =
            (0..enc_archive.len()).map(|i| enc_archive.by_index(i).unwrap().name().to_string()).collect();
        assert!(entry_names.iter().all(|name| !name.contains("orders")));

        let enc_header = read_package_header(&mut enc_archive).unwrap();
        assert!(enc_header.encrypted);
        let enc_meta = enc_header.encryption.as_ref().unwrap();
        assert_eq!(PackageCrypto::unlock("wrong-password", enc_meta).err().as_deref(), Some("INVALID_PASSWORD"));

        let crypto = PackageCrypto::unlock("S3cur3#Pass!", enc_meta).unwrap();
        let manifest: OgPackageManifest =
            serde_json::from_slice(&read_package_bytes(&mut enc_archive, "manifest.json", Some(&crypto)).unwrap())
                .unwrap();
        assert_eq!(manifest.tables[0].row_count, 2);

        // Verify streaming decrypt + SHA-256 + Zstd decode
        let table = &manifest.tables[0];
        let data_path = entry_name(&format!("{}/data.ndjson.zst", table.slot), true);
        let zip_file = enc_archive.by_name(&data_path).unwrap();
        let dec = StreamingChunkDecryptReader::new(zip_file, &crypto, data_path).unwrap();
        let hr = HashingReader::new(dec, table.data_sha256.clone());
        let decoder = zstd::stream::read::Decoder::new(hr).unwrap();
        let decoded_rows: Vec<Vec<Value>> =
            BufReader::new(decoder).lines().map(|l| serde_json::from_str(&l.unwrap()).unwrap()).collect();
        assert_eq!(decoded_rows.len(), 2);
        assert_eq!(decoded_rows[0][1], Value::from("hello\tworld\nline2"));
        assert_eq!(decoded_rows[1][1], Value::Null);
    }

    #[test]
    fn chunked_encryption_supports_multi_chunk_and_detects_tampering() {
        let (mut crypto, _) = PackageCrypto::create("chunk-pass").unwrap();
        crypto.chunk_size = 64;
        let payload = b"0123456789abcdef".repeat(20); // 320 bytes -> 5 chunks

        let mut encrypted = Vec::new();
        {
            let mut writer =
                ChunkedEncryptWriter::new(&mut encrypted, &crypto, "tables/0000/data.enc".to_string()).unwrap();
            writer.write_all(&payload).unwrap();
            writer.finish().unwrap();
        }

        let mut reader =
            StreamingChunkDecryptReader::new(Cursor::new(&encrypted), &crypto, "tables/0000/data.enc".to_string())
                .unwrap();
        let mut decrypted = Vec::new();
        reader.read_to_end(&mut decrypted).unwrap();
        assert_eq!(decrypted, payload);

        // Cross-entry swap detection via AAD
        let mut wrong_aad =
            StreamingChunkDecryptReader::new(Cursor::new(&encrypted), &crypto, "tables/0001/data.enc".to_string())
                .unwrap();
        let mut out = Vec::new();
        assert!(wrong_aad.read_to_end(&mut out).is_err());

        // Truncation detection
        let truncated = &encrypted[..encrypted.len() - 4];
        let mut trunc_reader =
            StreamingChunkDecryptReader::new(Cursor::new(truncated), &crypto, "tables/0000/data.enc".to_string())
                .unwrap();
        let mut out2 = Vec::new();
        assert!(trunc_reader.read_to_end(&mut out2).is_err());
    }

    #[test]
    fn splits_ddl_into_pre_and_post_data_and_rewrites_schema_safely() {
        let ddl = r#"
CREATE TABLE "yi_app"."orders" (
  id int PRIMARY KEY,
  note text DEFAULT 'yi_app.literal_kept'
);
-- comment mentioning yi_app.orders
COMMENT ON TABLE yi_app.orders IS 'Orders in yi_app.orders';
CREATE INDEX idx_orders_note ON yi_app.orders (note);
ALTER TABLE "yi_app"."orders" ADD CONSTRAINT fk_org FOREIGN KEY (org_id) REFERENCES yi_app.orgs(id);
"#;
        let rewritten = rewrite_ddl_schema(ddl, "yi_app", "yi_test", DatabaseType::OpenGauss);
        assert!(rewritten.contains(r#"CREATE TABLE "yi_test"."orders""#));
        assert!(rewritten.contains("DEFAULT 'yi_app.literal_kept'"));
        assert!(rewritten.contains("COMMENT ON TABLE \"yi_test\".orders IS 'Orders in yi_app.orders'"));
        assert!(rewritten.contains("ON \"yi_test\".orders (note)"));
        assert!(rewritten.contains("REFERENCES \"yi_test\".orgs(id)"));

        let split = split_table_ddl_phases(&rewritten, DatabaseType::OpenGauss);
        assert_eq!(split.pre_data.len(), 2);
        assert_eq!(split.post_data.len(), 2);
        assert!(split.pre_data[0].starts_with("CREATE TABLE"));
        assert!(split.post_data[0].starts_with("CREATE INDEX"));
        assert!(split.post_data[1].starts_with("ALTER TABLE"));
    }

    #[test]
    fn orders_tables_topologically_by_foreign_keys() {
        let mk = |name: &str, fks: &[&str]| OgPackageManifestTable {
            slot: name.to_string(),
            table_name: name.to_string(),
            source_schema: "public".to_string(),
            row_count: 0,
            column_count: 1,
            has_structure: true,
            has_data: false,
            data_sha256: None,
            foreign_key_tables: fks.iter().map(|s| s.to_string()).collect(),
        };
        let tables = vec![mk("order_items", &["orders"]), mk("orders", &["users"]), mk("users", &[])];
        let ordered = order_tables_by_foreign_keys(&tables);
        let names: Vec<&str> = ordered.iter().map(|t| t.table_name.as_str()).collect();
        assert_eq!(names, vec!["users", "orders", "order_items"]);
    }

    #[test]
    fn formats_copy_text_cells_with_proper_escaping() {
        assert_eq!(format_postgres_copy_text_cell(&Value::Null).unwrap(), "\\N");
        assert_eq!(format_postgres_copy_text_cell(&Value::Bool(true)).unwrap(), "t");
        assert_eq!(format_postgres_copy_text_cell(&Value::from("a\\b\tc\nd\re")).unwrap(), "a\\\\b\\tc\\nd\\re");
        assert!(format_postgres_copy_text_cell(&Value::from("bad\0nul")).is_err());
    }
}
