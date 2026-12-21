//! 配置变量表：可选的敏感值存储、AEAD 加密与 `${var:name}` 字符串插值。

use super::SqliteStore;
use ccb_core::repository::StoreError;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::digest::{Context, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const CONFIG_VAR_REF_PREFIX: &str = "${var:";
const ESCAPED_CONFIG_VAR_REF_PREFIX: &str = "$${var:";
const ENCRYPTED_VALUE_VERSION: u8 = 1;
const CONFIG_KEY_ENV: &str = "CCB_CONFIG_KEY";
const CONFIG_KEY_FILE_ENV: &str = "CCB_CONFIG_KEY_FILE";

#[derive(Clone)]
pub struct ConfigKey {
    bytes: [u8; 32],
}

impl std::fmt::Debug for ConfigKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ConfigKey(<redacted>)")
    }
}

impl ConfigKey {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, StoreError> {
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| StoreError("config key must be exactly 32 bytes".into()))?;
        Ok(Self { bytes })
    }

    pub fn from_hex(value: &str) -> Result<Self, StoreError> {
        let value = value.trim();
        if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(StoreError(
                "config key must be 64 hex characters (32 bytes)".into(),
            ));
        }
        let mut bytes = [0u8; 32];
        for (index, pair) in value.as_bytes().chunks_exact(2).enumerate() {
            let high = hex_nibble(pair[0])?;
            let low = hex_nibble(pair[1])?;
            bytes[index] = (high << 4) | low;
        }
        Ok(Self { bytes })
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        let raw = std::fs::read(path).map_err(|error| {
            StoreError(format!("read config key file {}: {error}", path.display()))
        })?;
        let trimmed = trim_ascii_whitespace(&raw);
        if trimmed.len() == 64 {
            let hex = std::str::from_utf8(trimmed).map_err(|_| {
                StoreError("config key file must contain 32 raw bytes or 64 hex characters".into())
            })?;
            return Self::from_hex(hex);
        }
        if trimmed.len() == 32 {
            return Self::from_bytes(trimmed);
        }
        Err(StoreError(
            "config key file must contain 32 raw bytes or 64 hex characters".into(),
        ))
    }

    pub fn from_env() -> Result<Option<Self>, StoreError> {
        if let Ok(path) = std::env::var(CONFIG_KEY_FILE_ENV) {
            let path = path.trim();
            if !path.is_empty() {
                return Self::from_file(path).map(Some);
            }
        }
        if let Ok(value) = std::env::var(CONFIG_KEY_ENV) {
            let value = value.trim();
            if !value.is_empty() {
                return Self::from_hex(value).map(Some);
            }
        }
        Ok(None)
    }
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn hex_nibble(byte: u8) -> Result<u8, StoreError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(StoreError("invalid hex digit in config key".into())),
    }
}

fn encrypt_value(name: &str, value: &str, key: &ConfigKey) -> Result<Vec<u8>, StoreError> {
    let rng = SystemRandom::new();
    let mut nonce = [0u8; NONCE_LEN];
    rng.fill(&mut nonce)
        .map_err(|_| StoreError("generate config encryption nonce".into()))?;
    let unbound = UnboundKey::new(&AES_256_GCM, &key.bytes)
        .map_err(|_| StoreError("initialize config encryption key".into()))?;
    let sealing = LessSafeKey::new(unbound);
    let aad = format!("ccb-config-var:{name}");
    let mut in_out = value.as_bytes().to_vec();
    sealing
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad.as_bytes()),
            &mut in_out,
        )
        .map_err(|_| StoreError("encrypt config variable".into()))?;
    let mut stored = Vec::with_capacity(1 + NONCE_LEN + in_out.len());
    stored.push(ENCRYPTED_VALUE_VERSION);
    stored.extend_from_slice(&nonce);
    stored.extend_from_slice(&in_out);
    Ok(stored)
}

fn decrypt_value(name: &str, stored: &[u8], key: &ConfigKey) -> Result<String, StoreError> {
    let header = 1 + NONCE_LEN;
    if stored.len() < header + 16 || stored[0] != ENCRYPTED_VALUE_VERSION {
        return Err(StoreError(format!(
            "config variable {name:?} has an invalid encrypted value"
        )));
    }
    let mut nonce = [0u8; NONCE_LEN];
    nonce.copy_from_slice(&stored[1..header]);
    let unbound = UnboundKey::new(&AES_256_GCM, &key.bytes)
        .map_err(|_| StoreError("initialize config encryption key".into()))?;
    let opening = LessSafeKey::new(unbound);
    let aad = format!("ccb-config-var:{name}");
    let mut in_out = stored[header..].to_vec();
    let plaintext = opening
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad.as_bytes()),
            &mut in_out,
        )
        .map_err(|_| StoreError(format!("decrypt config variable {name:?} failed")))?;
    String::from_utf8(plaintext.to_vec())
        .map_err(|_| StoreError(format!("config variable {name:?} is not valid UTF-8")))
}

pub fn is_valid_config_var_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn parse_var_reference(input: &str, start: usize) -> Option<(&str, usize)> {
    let rest = input.get(start..)?;
    if !rest.starts_with(CONFIG_VAR_REF_PREFIX) {
        return None;
    }
    let close = rest.find('}')?;
    let name = &rest[CONFIG_VAR_REF_PREFIX.len()..close];
    if !is_valid_config_var_name(name) {
        return None;
    }
    Some((name, start + close + 1))
}

/// 解析字符串中的 `${var:name}` 引用；`$${var:name}` 转义为字面量 `${var:name}`。
pub fn resolve_config_string(
    input: &str,
    vars: &BTreeMap<String, String>,
) -> Result<String, StoreError> {
    let mut output = String::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        let rest = &input[index..];
        if rest.starts_with(ESCAPED_CONFIG_VAR_REF_PREFIX) {
            if let Some((_, end)) = parse_var_reference(input, index + 1) {
                output.push_str(&input[index + 1..end]);
                index = end;
                continue;
            }
            output.push('$');
            index += 1;
            continue;
        }
        if rest.starts_with(CONFIG_VAR_REF_PREFIX) {
            if let Some((name, end)) = parse_var_reference(input, index) {
                let value = vars.get(name).ok_or_else(|| {
                    StoreError(format!("config variable {name:?} is not defined"))
                })?;
                output.push_str(value);
                index = end;
                continue;
            }
            output.push('$');
            index += 1;
            continue;
        }
        let ch = rest
            .chars()
            .next()
            .expect("index is always on a character boundary");
        output.push(ch);
        index += ch.len_utf8();
    }
    Ok(output)
}

pub fn resolve_config_json(
    value: &mut Value,
    vars: &BTreeMap<String, String>,
) -> Result<(), StoreError> {
    match value {
        Value::String(text) => {
            *text = resolve_config_string(text, vars)?;
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                resolve_config_json(item, vars)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                resolve_config_json(item, vars)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigVarMeta {
    pub name: String,
    pub encrypted: bool,
    pub sensitive: bool,
    pub updated_at: i64,
}

pub(crate) fn load_config_vars_from_conn(
    conn: &Connection,
) -> Result<BTreeMap<String, String>, StoreError> {
    load_config_vars_from_conn_with_key(conn, None)
}

fn load_config_vars_from_conn_with_key(
    conn: &Connection,
    explicit_key: Option<&ConfigKey>,
) -> Result<BTreeMap<String, String>, StoreError> {
    let mut statement =
        match conn.prepare("SELECT name, value, encrypted FROM config_vars ORDER BY name") {
            Ok(statement) => statement,
            Err(error) if error.to_string().contains("no such table: config_vars") => {
                return Ok(BTreeMap::new());
            }
            Err(error) => return Err(StoreError(format!("prepare config vars: {error}"))),
        };
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|error| StoreError(format!("query config vars: {error}")))?;
    let mut resolved_key = explicit_key.cloned();
    let mut vars = BTreeMap::new();
    for row in rows {
        let (name, stored, encrypted) =
            row.map_err(|error| StoreError(format!("read config var: {error}")))?;
        let value = if encrypted != 0 {
            if resolved_key.is_none() {
                resolved_key = ConfigKey::from_env()?;
            }
            let key = resolved_key.as_ref().ok_or_else(|| {
                StoreError(format!(
                    "config variable {name:?} is encrypted but no config key is configured"
                ))
            })?;
            decrypt_value(&name, &stored, key)?
        } else {
            String::from_utf8(stored)
                .map_err(|_| StoreError(format!("config variable {name:?} is not valid UTF-8")))?
        };
        vars.insert(name, value);
    }
    Ok(vars)
}

impl SqliteStore {
    pub fn set_config_var(
        &mut self,
        name: &str,
        value: &str,
        encrypted: bool,
        sensitive: bool,
        key: Option<&ConfigKey>,
    ) -> Result<(), StoreError> {
        if !is_valid_config_var_name(name) {
            return Err(StoreError(format!(
                "invalid config variable name {name:?}: use ASCII letters, digits, '_', '-' or '.'"
            )));
        }
        let stored = if encrypted {
            let key = key.ok_or_else(|| {
                StoreError("encrypted config variable requires a config key".into())
            })?;
            encrypt_value(name, value, key)?
        } else {
            value.as_bytes().to_vec()
        };
        let updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        self.lock()
            .execute(
                "INSERT INTO config_vars(name, value, encrypted, sensitive, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(name) DO UPDATE SET
                     value = excluded.value,
                     encrypted = excluded.encrypted,
                     sensitive = excluded.sensitive,
                     updated_at = excluded.updated_at",
                params![
                    name,
                    stored,
                    if encrypted { 1i64 } else { 0i64 },
                    if sensitive { 1i64 } else { 0i64 },
                    updated_at,
                ],
            )
            .map_err(|error| StoreError(format!("set config var {name:?}: {error}")))?;
        Ok(())
    }

    pub fn delete_config_var(&mut self, name: &str) -> Result<bool, StoreError> {
        let changed = self
            .lock()
            .execute("DELETE FROM config_vars WHERE name = ?1", [name])
            .map_err(|error| StoreError(format!("delete config var {name:?}: {error}")))?;
        Ok(changed > 0)
    }

    pub fn list_config_vars(&self) -> Result<Vec<ConfigVarMeta>, StoreError> {
        let conn = self.lock();
        let mut statement = conn
            .prepare(
                "SELECT name, encrypted, sensitive, updated_at
                 FROM config_vars ORDER BY name",
            )
            .map_err(|error| StoreError(format!("prepare config vars: {error}")))?;
        let rows = statement
            .query_map([], |row| {
                Ok(ConfigVarMeta {
                    name: row.get(0)?,
                    encrypted: row.get::<_, i64>(1)? != 0,
                    sensitive: row.get::<_, i64>(2)? != 0,
                    updated_at: row.get(3)?,
                })
            })
            .map_err(|error| StoreError(format!("query config vars: {error}")))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| StoreError(format!("read config var metadata: {error}")))
    }

    pub fn load_config_vars_with_key(
        &self,
        key: Option<&ConfigKey>,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        let conn = self.lock();
        load_config_vars_from_conn_with_key(&conn, key)
    }

    pub fn load_config_vars(&self) -> Result<BTreeMap<String, String>, StoreError> {
        self.load_config_vars_with_key(None)
    }

    /// 配置变量表的稳定摘要（不包含明文，只用于热更新指纹）。
    pub fn config_vars_digest(&self) -> Result<String, StoreError> {
        let conn = self.lock();
        let mut statement = conn
            .prepare(
                "SELECT name, value, encrypted, sensitive
                 FROM config_vars ORDER BY name",
            )
            .map_err(|error| StoreError(format!("prepare config vars: {error}")))?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, i64>(2)? != 0,
                    row.get::<_, i64>(3)? != 0,
                ))
            })
            .map_err(|error| StoreError(format!("query config vars: {error}")))?;
        let mut context = Context::new(&SHA256);
        for row in rows {
            let (name, value, encrypted, sensitive) =
                row.map_err(|error| StoreError(format!("read config var: {error}")))?;
            context.update(name.as_bytes());
            context.update(&[0]);
            context.update(&value);
            context.update(&[u8::from(encrypted), u8::from(sensitive)]);
        }
        let digest = context.finish();
        let mut output = String::with_capacity(64);
        for byte in digest.as_ref() {
            let _ = write!(&mut output, "{byte:02x}");
        }
        Ok(output)
    }
}
