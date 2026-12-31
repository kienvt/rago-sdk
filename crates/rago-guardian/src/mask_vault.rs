use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, LazyLock};

use base64::Engine;
use rago_core::{PiiDetectorPlugin, RagoError};
use rand::{Rng, RngCore};
use regex::Regex;
use zeroize::Zeroizing;

static EMAIL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b").ok());
static PHONE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:\+84|\b0)(?:3|5|7|8|9)(?:[\s.-]?\d){8}\b").ok());
static CARD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\b(?:\d[ -]?){13,19}\b").ok());
static API_KEY_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"\b(?:sk-(?:proj-|live-|test-)?[A-Za-z0-9_-]{16,}|ghp_[A-Za-z0-9]{20,}|AKIA[0-9A-Z]{16})\b")
        .ok()
});
static JWT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b").ok()
});
static PLACEHOLDER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\[\[RAGO_[A-Z0-9_]+_\d+\]\]").ok());

/// Numeric one-time codes and card/PIN secrets, recognized by the words that introduce them (#139).
static OTP_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:\botp\b|\bcv[vc]2?\b|mã\s+pin\b|\bpin\s+code\b|mật\s+khẩu|\bpassword\b|\bpasscode\b|mã\s+xác\s+(?:thực|nhận|minh))(?:[\s:=,.-]|(?:của|là|is|code|số|mã|em|anh|chị|tôi|mình|cháu|bác|my|your|được|nhận|vừa|gửi|đây|này|ạ|thì|nó)\b){1,16}(\d(?:[\s.-]?\d){2,9})\b",
    )
    .ok()
});
static PASSWORD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:mật\s+khẩu|\bpassword\b|\bpasscode\b)(?:\s+của\s+\w+)?\s*(?:là|is|[:=])\s*(\S{6,64})",
    )
    .ok()
});

/// Text shown in place of a value that must stay hidden.
pub const DEFAULT_REDACTION_TEXT: &str = "[REDACTED]";

/// Secrets that may reach an authorized tool during the run they were typed in, but are never
/// written to storage and never shown again (#139).
const ONE_WAY_TYPES: &[&str] = &["SECRET_OTP", "SECRET_PASSWORD"];

fn is_one_way(placeholder: &str) -> bool {
    placeholder.strip_prefix("[[RAGO_").is_some_and(|rest| {
        ONE_WAY_TYPES
            .iter()
            .any(|t| rest.strip_prefix(t).is_some_and(|r| r.starts_with('_')))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmaskPolicy {
    /// Restore original secret/PII values for authorized callers.
    UnmaskAuthorized,
    /// Never show PII: placeholders and any PII found in the answer itself are replaced with
    /// `GuardianConfig::redaction_text` (safe for untrusted outputs or logs, #138).
    KeepRedacted,
}

#[derive(Debug, Clone)]
struct DetectedSpan {
    range: Range<usize>,
    entity_type: String,
}

/// Zeroizing in-memory snapshot of a `MaskVault` used to preserve authorized PII unmasking
/// across HITL pause/resume boundaries without ever writing plaintext PII to disk/SQL.
#[derive(Clone)]
pub struct MaskVaultSnapshot {
    entries: Vec<(String, Zeroizing<String>)>,
    counters: HashMap<String, usize>,
}

impl std::fmt::Debug for MaskVaultSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaskVaultSnapshot")
            .field("entry_count", &self.entries.len())
            .finish()
    }
}

impl Drop for MaskVaultSnapshot {
    fn drop(&mut self) {
        self.entries.clear();
    }
}

const VAULT_BLOB_VERSION: u8 = 1;
const VAULT_NONCE_LEN: usize = 24;
const VAULT_TAG_LEN: usize = 32;

/// Key material used when neither `with_vault_key` nor `RAGO_VAULT_KEY` is configured (S33).
///
/// It is random and lives only in this process, so a leaked database cannot be decrypted. The
/// price is that placeholders created before a restart can no longer be resolved.
static EPHEMERAL_MASTER: LazyLock<Zeroizing<[u8; 32]>> = LazyLock::new(|| {
    let mut key = Zeroizing::new([0u8; 32]);
    rand::rng().fill_bytes(key.as_mut_slice());
    key
});

fn env_vault_master() -> Option<Zeroizing<[u8; 32]>> {
    let raw = Zeroizing::new(std::env::var("RAGO_VAULT_KEY").ok()?);
    if raw.trim().is_empty() {
        return None;
    }
    Some(Zeroizing::new(blake3::derive_key(
        "rago-vault-env-master-v1",
        raw.as_bytes(),
    )))
}

/// Whether a durable vault key is available, i.e. sealed vaults survive a process restart.
pub fn vault_key_configured(explicit_key: Option<&[u8; 32]>) -> bool {
    explicit_key.is_some() || env_vault_master().is_some()
}

/// Derives a 32-byte authenticated encryption key for persisting `MaskVaultSnapshot` blobs (#75, #82).
///
/// Priority:
/// 1. Explicit key configured via `Agent::with_vault_key(...)`.
/// 2. `RAGO_VAULT_KEY` environment variable (arbitrary secret passphrase / hex / base64).
/// 3. A random key that exists only in this process. Set one of the two above in production, and
///    whenever several processes share a database.
pub fn derive_vault_key(explicit_key: Option<&[u8; 32]>, tenant_id: &str, scope: &str) -> [u8; 32] {
    let master = explicit_key
        .map(|k| Zeroizing::new(*k))
        .or_else(env_vault_master)
        .unwrap_or_else(|| EPHEMERAL_MASTER.clone());
    derive_scoped_key(&master, tenant_id, scope)
}

/// Reproduces the key used up to v0.4.0, for reading blobs written by those versions only.
/// Never seal anything with it: without a configured key it is a constant from the source code.
pub fn derive_legacy_vault_key(
    explicit_key: Option<&[u8; 32]>,
    tenant_id: &str,
    scope: &str,
) -> [u8; 32] {
    let master = explicit_key
        .map(|k| Zeroizing::new(*k))
        .or_else(env_vault_master)
        .unwrap_or_else(|| {
            Zeroizing::new(blake3::derive_key(
                "rago-vault-default-master-v1",
                b"rago-sdk-default-local-vault-key",
            ))
        });
    derive_scoped_key(&master, tenant_id, scope)
}

fn derive_scoped_key(master: &[u8; 32], tenant_id: &str, scope: &str) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_keyed(master);
    hasher.update(b"tenant:");
    hasher.update(tenant_id.as_bytes());
    hasher.update(b":scope:");
    hasher.update(scope.as_bytes());
    *hasher.finalize().as_bytes()
}

impl MaskVaultSnapshot {
    /// Combines this snapshot with the one currently in storage, which another run of the same
    /// session may have written in the meantime. A placeholder that both runs gave to different
    /// people is blanked out: showing nothing is better than showing somebody else's data (#118).
    pub fn merge_stored(&mut self, stored: &MaskVaultSnapshot) {
        let mut by_name: HashMap<String, usize> = HashMap::new();
        for (idx, (placeholder, _)) in self.entries.iter().enumerate() {
            by_name.insert(placeholder.clone(), idx);
        }
        for (placeholder, secret) in &stored.entries {
            match by_name.get(placeholder) {
                Some(&idx) if self.entries[idx].1 != *secret => {
                    self.entries[idx].1 = Zeroizing::new(String::new());
                }
                Some(_) => {}
                None => self.entries.push((placeholder.clone(), secret.clone())),
            }
        }
        for (kind, count) in &stored.counters {
            let current = self.counters.entry(kind.clone()).or_insert(0);
            *current = (*current).max(*count);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.counters.is_empty()
    }

    /// Encrypts and authenticates this snapshot using keyed BLAKE3-XOF stream encryption +
    /// Encrypt-then-MAC (`[version:1][nonce:24][ciphertext:N][mac:32]`), zeroizing plaintext buffers.
    pub fn seal(&self, key: &[u8; 32]) -> Result<Vec<u8>, RagoError> {
        #[derive(serde::Serialize)]
        struct WireSnapshot<'a> {
            entries: Vec<(&'a str, &'a str)>,
            counters: &'a HashMap<String, usize>,
        }
        let wire = WireSnapshot {
            // #139: one-time codes and passwords must never reach storage, even encrypted.
            entries: self
                .entries
                .iter()
                .filter(|(k, _)| !is_one_way(k))
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect(),
            counters: &self.counters,
        };
        let plaintext = Zeroizing::new(serde_json::to_vec(&wire)?);

        let mut nonce = [0u8; VAULT_NONCE_LEN];
        rand::rng().fill_bytes(&mut nonce);

        let enc_key = Zeroizing::new(derive_subkey(key, &nonce, b"enc"));
        let mac_key = Zeroizing::new(derive_subkey(key, &nonce, b"mac"));

        let mut keystream = Zeroizing::new(vec![0u8; plaintext.len()]);
        let mut xof = blake3::Hasher::new_keyed(&enc_key);
        xof.update(&nonce);
        xof.finalize_xof().fill(&mut keystream);

        let mut ciphertext = Vec::with_capacity(plaintext.len());
        for (p, k) in plaintext.iter().zip(keystream.iter()) {
            ciphertext.push(p ^ k);
        }

        let mut mac_hasher = blake3::Hasher::new_keyed(&mac_key);
        mac_hasher.update(&[VAULT_BLOB_VERSION]);
        mac_hasher.update(&nonce);
        mac_hasher.update(&ciphertext);
        let tag = mac_hasher.finalize();

        let mut blob = Vec::with_capacity(1 + VAULT_NONCE_LEN + ciphertext.len() + VAULT_TAG_LEN);
        blob.push(VAULT_BLOB_VERSION);
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(&ciphertext);
        blob.extend_from_slice(tag.as_bytes());
        Ok(blob)
    }

    /// Verifies MAC in constant time and decrypts a sealed `MaskVaultSnapshot` blob.
    pub fn open(key: &[u8; 32], blob: &[u8]) -> Result<Self, RagoError> {
        let min_len = 1 + VAULT_NONCE_LEN + VAULT_TAG_LEN;
        if blob.len() < min_len || blob[0] != VAULT_BLOB_VERSION {
            return Err(RagoError::Internal(
                "invalid or unsupported encrypted MaskVault blob".to_string(),
            ));
        }
        let nonce = &blob[1..1 + VAULT_NONCE_LEN];
        let ct_end = blob.len() - VAULT_TAG_LEN;
        let ciphertext = &blob[1 + VAULT_NONCE_LEN..ct_end];
        let mut tag_arr = [0u8; VAULT_TAG_LEN];
        tag_arr.copy_from_slice(&blob[ct_end..]);

        let enc_key = Zeroizing::new(derive_subkey(key, nonce, b"enc"));
        let mac_key = Zeroizing::new(derive_subkey(key, nonce, b"mac"));

        let mut mac_hasher = blake3::Hasher::new_keyed(&mac_key);
        mac_hasher.update(&[VAULT_BLOB_VERSION]);
        mac_hasher.update(nonce);
        mac_hasher.update(ciphertext);
        let expected_tag = mac_hasher.finalize();
        // `blake3::Hash::eq` executes in constant time.
        if expected_tag != blake3::Hash::from(tag_arr) {
            return Err(RagoError::PolicyDenied(
                "MaskVault decryption authentication tag mismatch".to_string(),
            ));
        }

        let mut keystream = Zeroizing::new(vec![0u8; ciphertext.len()]);
        let mut xof = blake3::Hasher::new_keyed(&enc_key);
        xof.update(nonce);
        xof.finalize_xof().fill(&mut keystream);

        let mut plaintext = Zeroizing::new(Vec::with_capacity(ciphertext.len()));
        for (c, k) in ciphertext.iter().zip(keystream.iter()) {
            plaintext.push(c ^ k);
        }

        #[derive(serde::Deserialize)]
        struct WireSnapshotOwned {
            entries: Vec<(String, String)>,
            counters: HashMap<String, usize>,
        }
        let parsed: WireSnapshotOwned = serde_json::from_slice(&plaintext)?;
        Ok(Self {
            entries: parsed
                .entries
                .into_iter()
                .map(|(k, v)| (k, Zeroizing::new(v)))
                .collect(),
            counters: parsed.counters,
        })
    }

    pub fn seal_base64(&self, key: &[u8; 32]) -> Result<String, RagoError> {
        let raw = self.seal(key)?;
        Ok(base64::engine::general_purpose::STANDARD.encode(raw))
    }

    pub fn open_base64(key: &[u8; 32], encoded: &str) -> Result<Self, RagoError> {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|e| RagoError::Internal(format!("invalid base64 MaskVault blob: {e}")))?;
        Self::open(key, &raw)
    }
}

fn derive_subkey(key: &[u8; 32], nonce: &[u8], purpose: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_keyed(key);
    hasher.update(purpose);
    hasher.update(nonce);
    *hasher.finalize().as_bytes()
}

/// Two-way PII & Secret vault. All plaintext values are wrapped in `zeroize::Zeroizing<String>`
/// so sensitive data is wiped from RAM immediately on drop.
pub struct MaskVault {
    placeholder_to_secret: HashMap<String, Zeroizing<String>>,
    secret_to_placeholder: HashMap<String, String>,
    counters: HashMap<String, usize>,
    /// First index handed out for a type with no counter yet.
    first_index: usize,
    plugins: Vec<Arc<dyn PiiDetectorPlugin>>,
}

impl Default for MaskVault {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for MaskVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaskVault")
            .field("entry_count", &self.placeholder_to_secret.len())
            .field("plugins_count", &self.plugins.len())
            .finish()
    }
}

impl Drop for MaskVault {
    fn drop(&mut self) {
        // Explicit zeroization of reverse index keys as well.
        self.placeholder_to_secret.clear();
        self.secret_to_placeholder.clear();
    }
}

impl MaskVault {
    pub fn new() -> Self {
        Self {
            placeholder_to_secret: HashMap::new(),
            secret_to_placeholder: HashMap::new(),
            counters: HashMap::new(),
            first_index: 0,
            plugins: Vec::new(),
        }
    }

    /// Starts numbering from a random high index. Used when the session already contains
    /// placeholders this vault cannot read, so a new value never takes over an old number and
    /// shows one person's data as another's (#118).
    pub fn avoid_existing_placeholders(&mut self) {
        self.first_index = rand::rng().random_range(100_000..900_000_000);
    }

    pub fn with_plugins(mut self, plugins: Vec<Arc<dyn PiiDetectorPlugin>>) -> Self {
        self.plugins = plugins;
        self
    }

    pub fn add_plugin(&mut self, plugin: Arc<dyn PiiDetectorPlugin>) {
        self.plugins.push(plugin);
    }

    pub fn len(&self) -> usize {
        self.placeholder_to_secret.len()
    }

    pub fn is_empty(&self) -> bool {
        self.placeholder_to_secret.is_empty()
    }

    /// Scans `text` for secrets & PII (built-in regex/Luhn/entropy + external plugins)
    /// and replaces every match with a deterministic session placeholder `[[RAGO_<TYPE>_<N>]]`.
    pub fn mask(&mut self, text: &str) -> String {
        let merged = self.detect_merged(text);
        if merged.is_empty() {
            return text.to_string();
        }
        let mut result = String::with_capacity(text.len());
        let mut cursor = 0usize;
        for span in merged {
            result.push_str(&text[cursor..span.range.start]);
            let secret_slice = &text[span.range.start..span.range.end];
            let placeholder = self.intern_secret(&span.entity_type, secret_slice);
            result.push_str(&placeholder);
            cursor = span.range.end;
        }
        result.push_str(&text[cursor..]);
        result
    }

    /// Replaces every placeholder and every PII/secret found in `text` with `replacement` (#138).
    /// `context` is text already released just before `text`; detectors that rely on preceding
    /// words ("STK …") see it, but it is not returned.
    pub fn redact(&self, context: &str, text: &str, replacement: &str) -> String {
        let without_placeholders = match PLACEHOLDER_RE.as_ref() {
            Some(re) => re.replace_all(text, regex::NoExpand(replacement)),
            None => text.into(),
        };
        let joined = format!("{context}{without_placeholders}");
        let mut out = String::with_capacity(joined.len());
        let mut cursor = context.len();
        for span in self.detect_merged(&joined) {
            if span.range.end <= cursor {
                continue;
            }
            out.push_str(&joined[cursor..span.range.start.max(cursor)]);
            out.push_str(replacement);
            cursor = span.range.end;
        }
        out.push_str(&joined[cursor..]);
        out
    }

    fn detect_merged(&self, text: &str) -> Vec<DetectedSpan> {
        let mut spans = self.detect_all(text);

        // Sort by start ascending, then longer spans first; resolve overlaps greedily.
        spans.sort_by(|a, b| {
            a.range
                .start
                .cmp(&b.range.start)
                .then_with(|| b.range.len().cmp(&a.range.len()))
        });

        let mut merged: Vec<DetectedSpan> = Vec::with_capacity(spans.len());
        let mut last_end = 0usize;
        for span in spans {
            if span.range.start < last_end
                || span.range.end > text.len()
                || !text.is_char_boundary(span.range.start)
                || !text.is_char_boundary(span.range.end)
            {
                continue;
            }
            last_end = span.range.end;
            merged.push(span);
        }
        merged
    }

    /// Selectively restores placeholders in `text` according to `UnmaskPolicy`. One-time codes and
    /// passwords are never restored into text, only into authorized tool arguments (#139).
    pub fn unmask(&self, text: &str, policy: UnmaskPolicy) -> String {
        if policy == UnmaskPolicy::KeepRedacted {
            return text.to_string();
        }
        self.restore(text, false)
    }

    fn restore(&self, text: &str, include_one_way: bool) -> String {
        let Some(re) = PLACEHOLDER_RE.as_ref() else {
            return text.to_string();
        };

        let mut out = String::with_capacity(text.len());
        let mut last = 0usize;
        for m in re.find_iter(text) {
            out.push_str(&text[last..m.start()]);
            let token = m.as_str();
            let secret = self.placeholder_to_secret.get(token);
            if (!include_one_way && is_one_way(token)) || secret.is_some_and(|s| s.is_empty()) {
                out.push_str(DEFAULT_REDACTION_TEXT);
            } else if let Some(secret) = secret {
                out.push_str(secret.as_str());
            } else {
                out.push_str(token);
            }
            last = m.end();
        }
        out.push_str(&text[last..]);
        out
    }

    /// Recursively restores placeholders in JSON string values for an authorized tool call.
    pub fn unmask_json_value(&self, value: &serde_json::Value) -> serde_json::Value {
        if self.placeholder_to_secret.is_empty() {
            return value.clone();
        }
        match value {
            serde_json::Value::String(s) => serde_json::Value::String(self.restore(s, true)),
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(|i| self.unmask_json_value(i)).collect())
            }
            serde_json::Value::Object(map) => {
                let mut out = serde_json::Map::with_capacity(map.len());
                for (k, v) in map {
                    out.insert(k.clone(), self.unmask_json_value(v));
                }
                serde_json::Value::Object(out)
            }
            other => other.clone(),
        }
    }

    /// Exports a zeroizing in-memory snapshot of the vault mappings.
    pub fn export_snapshot(&self) -> MaskVaultSnapshot {
        MaskVaultSnapshot {
            entries: self
                .placeholder_to_secret
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            counters: self.counters.clone(),
        }
    }

    /// Restores entries from a `MaskVaultSnapshot` into this vault.
    pub fn import_snapshot(&mut self, snapshot: MaskVaultSnapshot) {
        for (placeholder, secret) in &snapshot.entries {
            if !secret.is_empty() {
                self.secret_to_placeholder
                    .insert(secret.as_str().to_string(), placeholder.clone());
            }
            self.placeholder_to_secret
                .insert(placeholder.clone(), secret.clone());
        }
        for (k, v) in &snapshot.counters {
            let cur = self.counters.entry(k.clone()).or_insert(0);
            *cur = (*cur).max(*v);
        }
    }

    fn intern_secret(&mut self, entity_type: &str, secret: &str) -> String {
        if let Some(existing) = self.secret_to_placeholder.get(secret) {
            return existing.clone();
        }
        let normalized_type: String = entity_type
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        let next_idx = self
            .counters
            .entry(normalized_type.clone())
            .or_insert(self.first_index);
        *next_idx += 1;
        let placeholder = format!("[[RAGO_{normalized_type}_{next_idx}]]");
        self.placeholder_to_secret
            .insert(placeholder.clone(), Zeroizing::new(secret.to_string()));
        self.secret_to_placeholder
            .insert(secret.to_string(), placeholder.clone());
        placeholder
    }

    fn detect_all(&self, text: &str) -> Vec<DetectedSpan> {
        let mut spans = Vec::new();

        if let Some(re) = API_KEY_RE.as_ref() {
            for m in re.find_iter(text) {
                if shannon_entropy(m.as_str()) >= 3.5 {
                    spans.push(DetectedSpan {
                        range: m.start()..m.end(),
                        entity_type: "SECRET_KEY".to_string(),
                    });
                }
            }
        }

        if let Some(re) = JWT_RE.as_ref() {
            for m in re.find_iter(text) {
                if shannon_entropy(m.as_str()) >= 4.0 {
                    spans.push(DetectedSpan {
                        range: m.start()..m.end(),
                        entity_type: "SECRET_JWT".to_string(),
                    });
                }
            }
        }

        if let Some(re) = EMAIL_RE.as_ref() {
            for m in re.find_iter(text) {
                spans.push(DetectedSpan {
                    range: m.start()..m.end(),
                    entity_type: "PII_EMAIL".to_string(),
                });
            }
        }

        if let Some(re) = CARD_RE.as_ref() {
            for m in re.find_iter(text) {
                let digits: String = m.as_str().chars().filter(char::is_ascii_digit).collect();
                if (13..=19).contains(&digits.len()) && luhn_valid(&digits) {
                    spans.push(DetectedSpan {
                        range: m.start()..m.end(),
                        entity_type: "PII_CARD".to_string(),
                    });
                }
            }
        }

        if let Some(re) = PHONE_RE.as_ref() {
            for m in re.find_iter(text) {
                spans.push(DetectedSpan {
                    range: m.start()..m.end(),
                    entity_type: "PII_PHONE".to_string(),
                });
            }
        }

        for plugin in &self.plugins {
            for pii in plugin.detect(text) {
                if pii.byte_range.start < pii.byte_range.end
                    && pii.byte_range.end <= text.len()
                    && text.is_char_boundary(pii.byte_range.start)
                    && text.is_char_boundary(pii.byte_range.end)
                {
                    spans.push(DetectedSpan {
                        range: pii.byte_range,
                        entity_type: pii.entity_type,
                    });
                }
            }
        }

        // Last, so that a value another detector recognizes (e.g. a phone number) keeps its type.
        if let Some(re) = OTP_RE.as_ref() {
            for m in re.captures_iter(text).filter_map(|c| c.get(1)) {
                spans.push(DetectedSpan {
                    range: m.range(),
                    entity_type: "SECRET_OTP".to_string(),
                });
            }
        }
        if let Some(re) = PASSWORD_RE.as_ref() {
            for m in re.captures_iter(text).filter_map(|c| c.get(1)) {
                let value = m
                    .as_str()
                    .trim_end_matches(['.', ',', ';', '!', '?', ')', '"']);
                if value.len() >= 6
                    && value.chars().any(|c| c.is_ascii_digit())
                    && value.chars().any(char::is_alphabetic)
                {
                    spans.push(DetectedSpan {
                        range: m.start()..m.start() + value.len(),
                        entity_type: "SECRET_PASSWORD".to_string(),
                    });
                }
            }
        }

        spans
    }
}

/// Sensitive JSON key substrings whose values are unconditionally replaced with `"[REDACTED]"`
/// when redacting tool call arguments for events and logs.
const SENSITIVE_KEY_SUBSTRINGS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "authorization",
    "cookie",
    "private_key",
    "credential",
    "access_key",
    "refresh_token",
    "bearer",
    "client_secret",
    "cvv",
    "cccd",
    "ssn",
];

/// Benign pagination & LLM token-accounting keys exempted from `"token"` redaction (#87).
const SAFE_TOKEN_KEYS: &[&str] = &[
    "page_token",
    "next_page_token",
    "prev_page_token",
    "previous_page_token",
    "continuation_token",
    "cursor_token",
    "sync_token",
    "max_tokens",
    "max_output_tokens",
    "max_completion_tokens",
    "prompt_tokens",
    "completion_tokens",
    "total_tokens",
    "input_tokens",
    "output_tokens",
    "token_count",
    "tokens_used",
    "budget_tokens",
    "cache_read_tokens",
    "cache_creation_tokens",
    "tokenizer",
];

fn is_sensitive_json_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    let normalized = lower.replace('-', "_");
    if SAFE_TOKEN_KEYS.contains(&normalized.as_str()) {
        return false;
    }
    SENSITIVE_KEY_SUBSTRINGS
        .iter()
        .any(|pat| normalized.contains(pat))
}

/// Recursively redacts sensitive JSON keys (passwords, tokens, API keys, secrets) and masks
/// any embedded PII/secrets inside string values using `vault` (or a fresh ephemeral `MaskVault`).
pub fn redact_sensitive_json(
    value: &serde_json::Value,
    vault: Option<&mut MaskVault>,
) -> serde_json::Value {
    match vault {
        Some(v) => redact_json_inner(value, v),
        None => {
            let mut ephemeral = MaskVault::new();
            redact_json_inner(value, &mut ephemeral)
        }
    }
}

fn redact_json_inner(value: &serde_json::Value, vault: &mut MaskVault) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(vault.mask(s)),
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|item| redact_json_inner(item, vault))
                .collect(),
        ),
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if is_sensitive_json_key(k) {
                    out.insert(
                        k.clone(),
                        serde_json::Value::String("[REDACTED]".to_string()),
                    );
                } else {
                    out.insert(k.clone(), redact_json_inner(v, vault));
                }
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Validates a digit string using the standard Luhn checksum algorithm.
pub fn luhn_valid(digits: &str) -> bool {
    if digits.len() < 13 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let mut sum = 0u32;
    let mut double = false;
    for b in digits.bytes().rev() {
        let mut d = u32::from(b - b'0');
        if double {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
        double = !double;
    }
    sum.is_multiple_of(10)
}

/// Computes Shannon entropy in bits per character.
pub fn shannon_entropy(s: &str) -> f64 {
    if s.is_empty() {
        return 0.0;
    }
    let mut freq = [0usize; 256];
    let len = s.len() as f64;
    for b in s.bytes() {
        freq[usize::from(b)] += 1;
    }
    let mut entropy = 0.0;
    for &count in &freq {
        if count > 0 {
            let p = (count as f64) / len;
            entropy -= p * p.log2();
        }
    }
    entropy
}

#[cfg(test)]
mod tests {
    use rago_core::PiiSpan;

    use super::*;

    struct MockVnCccdPlugin;

    impl PiiDetectorPlugin for MockVnCccdPlugin {
        fn plugin_id(&self) -> &str {
            "mock-vn-cccd"
        }

        fn detect(&self, text: &str) -> Vec<PiiSpan> {
            let re = Regex::new(r"\b0[0-9]{11}\b").unwrap();
            re.find_iter(text)
                .map(|m| PiiSpan {
                    byte_range: m.start()..m.end(),
                    entity_type: "VN_CCCD".to_string(),
                    confidence: 0.99,
                })
                .collect()
        }
    }

    #[test]
    fn masks_and_selectively_unmasks_email_phone_api_key_and_jwt() {
        let mut vault = MaskVault::new();
        let input = "Liên hệ an.nguyen@gov.vn, SĐT 0912345678, key sk-proj-AbCdEf1234567890XyZ123, jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
        let masked = vault.mask(input);

        assert!(!masked.contains("an.nguyen@gov.vn"));
        assert!(!masked.contains("0912345678"));
        assert!(!masked.contains("sk-proj-AbCdEf1234567890XyZ123"));
        assert!(!masked.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert_eq!(vault.len(), 4);

        assert_eq!(vault.unmask(&masked, UnmaskPolicy::KeepRedacted), masked);
        assert_eq!(vault.unmask(&masked, UnmaskPolicy::UnmaskAuthorized), input);
    }

    #[test]
    fn luhn_validation_masks_real_card_and_ignores_non_luhn_id() {
        let mut vault = MaskVault::new();
        // 4532015112830366 is a valid Luhn Visa test number; 1234567812345671 fails Luhn (sum=61).
        let input = "Thẻ 4532-0151-1283-0366 và mã hồ sơ 1234567812345671";
        let masked = vault.mask(input);
        assert!(!masked.contains("4532-0151-1283-0366"));
        assert!(masked.contains("[[RAGO_PII_CARD_1]]"));
        assert!(masked.contains("1234567812345671"));
    }

    #[test]
    fn deterministic_placeholder_reuses_same_token_for_duplicate_secret() {
        let mut vault = MaskVault::new();
        let masked = vault.mask("Email: a@b.vn và nhắc lại a@b.vn");
        assert_eq!(
            masked,
            "Email: [[RAGO_PII_EMAIL_1]] và nhắc lại [[RAGO_PII_EMAIL_1]]"
        );
        assert_eq!(vault.len(), 1);
    }

    #[test]
    fn one_time_codes_reach_tools_but_never_text_or_storage() {
        let mut vault = MaskVault::new();
        let masked = vault.mask("mã OTP của em là 482913, mật khẩu là Abc@12345.");
        assert!(
            !masked.contains("482913") && !masked.contains("Abc@12345"),
            "{masked}"
        );
        assert!(
            masked.contains("[[RAGO_SECRET_OTP_1]]") && masked.ends_with('.'),
            "{masked}"
        );
        let shown = vault.unmask(
            "Mã là [[RAGO_SECRET_OTP_1]]",
            UnmaskPolicy::UnmaskAuthorized,
        );
        assert_eq!(shown, "Mã là [REDACTED]");
        let args = vault.unmask_json_value(&serde_json::json!({"code": "[[RAGO_SECRET_OTP_1]]"}));
        assert_eq!(args["code"], "482913");

        let key = [3u8; 32];
        let sealed = vault.export_snapshot().seal(&key).unwrap();
        let mut restored = MaskVault::new();
        restored.import_snapshot(MaskVaultSnapshot::open(&key, &sealed).unwrap());
        assert!(restored.is_empty());
        assert_eq!(restored.mask("OTP: 555666"), "OTP: [[RAGO_SECRET_OTP_2]]");
    }

    #[test]
    fn concurrent_runs_never_swap_values_between_people() {
        let (mut a, mut b) = (MaskVault::new(), MaskVault::new());
        a.mask("gọi 0912345678");
        b.mask("gọi 0987654321, mail x@y.vn");
        let mut merged = b.export_snapshot();
        merged.merge_stored(&a.export_snapshot());
        // The first run saves again and must not bring its own value back.
        let mut again = a.export_snapshot();
        again.merge_stored(&merged);
        let mut next = MaskVault::new();
        next.import_snapshot(again);
        let shown = next.unmask(
            "[[RAGO_PII_PHONE_1]] [[RAGO_PII_EMAIL_1]]",
            UnmaskPolicy::UnmaskAuthorized,
        );
        assert_eq!(shown, "[REDACTED] x@y.vn");
        assert_eq!(next.mask("0911222333"), "[[RAGO_PII_PHONE_2]]");
    }

    #[test]
    fn otp_words_without_a_code_are_left_alone() {
        let mut vault = MaskVault::new();
        for text in [
            "Mã OTP hết hạn sau 300 giây",
            "Mật khẩu là gì vậy ạ",
            "Mật khẩu phải có ít nhất 12 ký tự",
            "Pin 5000 mAh dùng được bao lâu",
        ] {
            assert_eq!(vault.mask(text), text);
        }
        assert!(vault.mask("OTP số 0912345678").contains("PII_PHONE"));
    }

    #[test]
    fn redact_hides_placeholders_and_new_pii_using_context() {
        let vault = MaskVault::new();
        assert_eq!(
            vault.redact(
                "mã OTP ",
                "là 482913, gọi 0912345678 [[RAGO_PII_EMAIL_4]]",
                "***"
            ),
            "là ***, gọi *** ***"
        );
        assert_eq!(vault.redact("gọi 0912345678 ", "nhé", "***"), "nhé");
    }

    #[test]
    fn unconfigured_key_is_not_the_published_constant() {
        // Reading old blobs still works, but nothing new is sealed with the public constant.
        assert_ne!(
            derive_vault_key(None, "t", "a"),
            derive_legacy_vault_key(None, "t", "a")
        );
        let key = [5u8; 32];
        assert_eq!(
            derive_vault_key(Some(&key), "t", "a"),
            derive_legacy_vault_key(Some(&key), "t", "a")
        );
    }

    #[test]
    fn debug_representation_never_leaks_plaintext_secrets() {
        let mut vault = MaskVault::new();
        let _ = vault.mask("secret sk-proj-SuperSecretValue9988776655");
        let dbg = format!("{vault:?}");
        assert!(!dbg.contains("SuperSecretValue"));
        assert!(dbg.contains("entry_count: 1"));
    }

    #[test]
    fn custom_pii_detector_plugin_integrates_seamlessly() {
        let mut vault = MaskVault::new().with_plugins(vec![Arc::new(MockVnCccdPlugin)]);
        let masked = vault.mask("Ông Nguyễn Văn A, CCCD 001095012345.");
        assert_eq!(masked, "Ông Nguyễn Văn A, CCCD [[RAGO_VN_CCCD_1]].");
        assert_eq!(
            vault.unmask(&masked, UnmaskPolicy::UnmaskAuthorized),
            "Ông Nguyễn Văn A, CCCD 001095012345."
        );
    }
}
