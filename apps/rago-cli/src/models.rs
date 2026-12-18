use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use rago::{Model, ModelSpec, ProviderRegistry, RagoError};
use serde::{Deserialize, Serialize};

/// Non-secret model profile entry stored in `ModelCatalog` and `config.toml`.
/// Never stores raw API keys — only environment variable names (e.g., `OPENAI_API_KEY`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfileEntry {
    pub provider: String,
    pub model_id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
}

impl ModelProfileEntry {
    pub fn new(
        provider: impl Into<String>,
        model_id: impl Into<String>,
        label: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            model_id: model_id.into(),
            label: label.into(),
            base_url: None,
            api_key_env: None,
        }
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    pub fn with_api_key_env(mut self, env_var: impl Into<String>) -> Self {
        self.api_key_env = Some(env_var.into());
        self
    }

    pub fn key(&self) -> String {
        format!("{}:{}", self.provider, self.model_id)
    }

    pub fn display_endpoint(&self) -> &str {
        self.base_url
            .as_deref()
            .unwrap_or(if self.label.is_empty() {
                "default endpoint"
            } else {
                &self.label
            })
    }

    pub fn to_model_spec(&self) -> ModelSpec {
        ModelSpec {
            provider: self.provider.clone(),
            model_id: self.model_id.clone(),
            base_url: self.base_url.clone(),
            api_key_env: self.api_key_env.clone(),
            temperature: None,
            max_output_tokens: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ModelCatalogFile {
    #[serde(default)]
    active_key: Option<String>,
    #[serde(default)]
    models: Vec<ModelProfileEntry>,
}

#[derive(Clone, Default)]
pub struct ModelCatalog {
    entries: Vec<ModelProfileEntry>,
    active_index: usize,
    runtime_models: HashMap<String, Arc<dyn Model>>,
}

impl ModelCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_defaults() -> Self {
        let mut catalog = Self::new();
        let _ = catalog.register_profile(
            ModelProfileEntry::new("openai", "gpt-5-mini", "Cloud Default")
                .with_api_key_env("OPENAI_API_KEY"),
        );
        let _ = catalog.register_profile(
            ModelProfileEntry::new("openai", "gpt-5", "High Reasoning")
                .with_api_key_env("OPENAI_API_KEY"),
        );
        let _ = catalog.register_profile(
            ModelProfileEntry::new("openai-compat", "qwen2.5-coder", "Local Ollama")
                .with_base_url("http://localhost:11434/v1"),
        );
        catalog
    }

    pub fn register_profile(&mut self, entry: ModelProfileEntry) -> Result<usize, RagoError> {
        if entry.provider.trim().is_empty() || entry.model_id.trim().is_empty() {
            return Err(RagoError::InvalidSpec(
                "model profile requires non-empty provider and model_id".to_string(),
            ));
        }
        if let Some(ref env_name) = entry.api_key_env
            && (env_name.starts_with("sk-") || env_name.contains(' '))
        {
            return Err(RagoError::InvalidSpec(
                "api_key_env must be an env var name (e.g. OPENAI_API_KEY), never a raw secret key"
                    .to_string(),
            ));
        }
        let key = entry.key();
        if let Some(pos) = self.entries.iter().position(|e| e.key() == key) {
            self.entries[pos] = entry;
            Ok(pos)
        } else {
            self.entries.push(entry);
            Ok(self.entries.len() - 1)
        }
    }

    pub fn register_runtime_model(
        &mut self,
        entry: ModelProfileEntry,
        model: Arc<dyn Model>,
    ) -> Result<usize, RagoError> {
        let key = entry.key();
        let idx = self.register_profile(entry)?;
        self.runtime_models.insert(key, model);
        Ok(idx)
    }

    pub fn entries(&self) -> &[ModelProfileEntry] {
        &self.entries
    }

    pub fn active_index(&self) -> usize {
        self.active_index
    }

    pub fn active(&self) -> Option<&ModelProfileEntry> {
        self.entries.get(self.active_index)
    }

    pub fn select_by_index(&mut self, index: usize) -> Result<&ModelProfileEntry, RagoError> {
        if index >= self.entries.len() {
            return Err(RagoError::InvalidSpec(format!(
                "model index {index} out of bounds"
            )));
        }
        self.active_index = index;
        Ok(&self.entries[index])
    }

    pub fn select_by_query(&mut self, query: &str) -> Result<&ModelProfileEntry, RagoError> {
        let q = query.trim();
        if let Ok(one_based) = q.parse::<usize>()
            && one_based >= 1
            && one_based <= self.entries.len()
        {
            return self.select_by_index(one_based - 1);
        }
        let q_lower = q.to_ascii_lowercase();
        if let Some(pos) = self.entries.iter().position(|e| {
            e.key().eq_ignore_ascii_case(&q_lower)
                || e.model_id.eq_ignore_ascii_case(&q_lower)
                || e.key().to_ascii_lowercase().contains(&q_lower)
        }) {
            return self.select_by_index(pos);
        }
        Err(RagoError::InvalidSpec(format!(
            "model '{q}' not found (use '/model add <provider> <model_id>' to register)"
        )))
    }

    pub fn resolve_active_model(
        &self,
        providers: &ProviderRegistry,
    ) -> Result<Arc<dyn Model>, RagoError> {
        let active = self
            .active()
            .ok_or_else(|| RagoError::InvalidSpec("no model registered".to_string()))?;
        if let Some(m) = self.runtime_models.get(&active.key()) {
            return Ok(Arc::clone(m));
        }
        providers.resolve_model(&active.to_model_spec())
    }

    pub fn save_toml(&self, path: &Path) -> Result<(), RagoError> {
        let payload = ModelCatalogFile {
            active_key: self.active().map(ModelProfileEntry::key),
            models: self.entries.clone(),
        };
        let serialized = toml::to_string_pretty(&payload)
            .map_err(|e| RagoError::Storage(format!("failed to serialize models: {e}")))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| RagoError::Storage(format!("failed to create dir: {e}")))?;
        }
        std::fs::write(path, serialized)
            .map_err(|e| RagoError::Storage(format!("failed to write models: {e}")))
    }

    pub fn load_toml(path: &Path) -> Result<Self, RagoError> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| RagoError::Storage(format!("failed to read models: {e}")))?;
        let parsed: ModelCatalogFile = toml::from_str(&raw)
            .map_err(|e| RagoError::InvalidSpec(format!("invalid models TOML: {e}")))?;
        let mut catalog = Self::new();
        for entry in parsed.models {
            catalog.register_profile(entry)?;
        }
        if let Some(active_key) = parsed.active_key
            && let Some(pos) = catalog.entries.iter().position(|e| e.key() == active_key)
        {
            catalog.active_index = pos;
        }
        Ok(catalog)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ModelPickerModal {
    pub open: bool,
    pub selected: usize,
    pub register_input: Option<String>,
    pub error_message: Option<String>,
}

impl ModelPickerModal {
    pub fn open_at(&mut self, active_index: usize) {
        self.open = true;
        self.selected = active_index;
        self.register_input = None;
        self.error_message = None;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.register_input = None;
        self.error_message = None;
    }

    pub fn move_up(&mut self, len: usize) {
        if len > 0 {
            self.selected = if self.selected == 0 {
                len - 1
            } else {
                self.selected - 1
            };
        }
    }

    pub fn move_down(&mut self, len: usize) {
        if len > 0 {
            self.selected = (self.selected + 1) % len;
        }
    }
}
