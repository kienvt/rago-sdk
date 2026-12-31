use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use rago_agent::{Agent, AgentFactory, ToolRegistry};
use rago_core::{AgentSpec, HookRegistry, Model, RagoError, SkillCatalog, Storage};
use rago_provider::ProviderRegistry;
use rago_security::SecurityGuard;

/// Factory callback that instantiates a runnable `Agent` from an `AgentSpec`
/// during hot-reload or dynamic `POST /v1/agents` registration.
pub type AgentBuilderFn = Arc<dyn Fn(&AgentSpec) -> Result<Arc<Agent>, RagoError> + Send + Sync>;

#[derive(Clone)]
pub struct RegisteredAgent {
    pub spec: AgentSpec,
    pub agent: Arc<Agent>,
}

/// Lock-free hot-reloadable registry of live `Agent` instances backed by `ArcSwap`.
#[derive(Clone)]
pub struct AgentRegistry {
    agents: Arc<ArcSwap<BTreeMap<String, RegisteredAgent>>>,
    skills: Arc<ArcSwap<Option<Arc<dyn SkillCatalog>>>>,
    builder: AgentBuilderFn,
    /// Agent ids loaded from each spec directory.
    from_files: Arc<Mutex<BTreeMap<PathBuf, BTreeSet<String>>>>,
}

impl AgentRegistry {
    pub fn new(builder: AgentBuilderFn) -> Self {
        Self {
            agents: Arc::new(ArcSwap::from_pointee(BTreeMap::new())),
            skills: Arc::new(ArcSwap::from_pointee(None)),
            builder,
            from_files: Arc::default(),
        }
    }

    /// Attaches a `SkillCatalog` used to validate `spec.skills` and inject Progressive Disclosure
    /// summaries whenever agents are registered or hot-reloaded (#67).
    pub fn with_skill_catalog(self, catalog: Arc<dyn SkillCatalog>) -> Self {
        self.skills.store(Arc::new(Some(catalog)));
        self
    }

    /// Convenience builder creating agents using a shared `ProviderRegistry`, `ToolRegistry`,
    /// `HookRegistry`, optional `SecurityGuard`, and optional `Storage`.
    pub fn with_factory(
        providers: ProviderRegistry,
        tools: ToolRegistry,
        hooks: HookRegistry,
        security: Option<SecurityGuard>,
        storage: Option<Arc<dyn Storage>>,
    ) -> Self {
        let skills_slot: Arc<ArcSwap<Option<Arc<dyn SkillCatalog>>>> =
            Arc::new(ArcSwap::from_pointee(None));
        let skills_for_builder = Arc::clone(&skills_slot);
        let builder: AgentBuilderFn = Arc::new(move |spec: &AgentSpec| {
            let catalog_guard = skills_for_builder.load();
            let mut agent = if let Some(catalog) = catalog_guard.as_ref().as_ref() {
                AgentFactory::from_spec_with_skills(
                    spec.clone(),
                    &providers,
                    tools.clone(),
                    hooks.clone(),
                    catalog.as_ref(),
                )?
            } else {
                AgentFactory::from_spec(spec.clone(), &providers, tools.clone(), hooks.clone())?
            };
            if let Some(sec) = &security {
                agent = agent.with_security(sec.clone());
            }
            if let Some(store) = &storage {
                agent = agent.with_storage(Arc::clone(store));
            }
            Ok(Arc::new(agent))
        });
        Self {
            agents: Arc::new(ArcSwap::from_pointee(BTreeMap::new())),
            skills: skills_slot,
            builder,
            from_files: Arc::default(),
        }
    }

    /// Convenience builder using a single shared `Model` (ideal for tests or fixed on-prem deployments).
    pub fn with_fixed_model(
        model: Arc<dyn Model>,
        tools: ToolRegistry,
        hooks: HookRegistry,
        security: Option<SecurityGuard>,
        storage: Option<Arc<dyn Storage>>,
    ) -> Self {
        let skills_slot: Arc<ArcSwap<Option<Arc<dyn SkillCatalog>>>> =
            Arc::new(ArcSwap::from_pointee(None));
        let skills_for_builder = Arc::clone(&skills_slot);
        let builder: AgentBuilderFn = Arc::new(move |spec: &AgentSpec| {
            let mut effective_spec = spec.clone();
            if !effective_spec.skills.is_empty() {
                let catalog_guard = skills_for_builder.load();
                let catalog = catalog_guard.as_ref().as_ref().ok_or_else(|| {
                    RagoError::InvalidSpec(format!(
                        "AgentSpec '{}' declares skills {:?} but no SkillCatalog was configured on AgentRegistry",
                        effective_spec.id, effective_spec.skills
                    ))
                })?;
                for skill_name in &effective_spec.skills {
                    if !catalog.has_skill(skill_name) {
                        return Err(RagoError::InvalidSpec(format!(
                            "unknown skill '{skill_name}' declared in AgentSpec '{}'",
                            effective_spec.id
                        )));
                    }
                }
                if let Some(summary) = catalog.prompt_summary_for(&effective_spec.skills) {
                    if !effective_spec.instructions.is_empty() {
                        effective_spec.instructions.push_str("\n\n");
                    }
                    effective_spec.instructions.push_str(&summary);
                }
            }
            let filtered_tools = tools.filter_for_spec(&effective_spec)?;
            let mut agent = Agent::new(
                effective_spec,
                Arc::clone(&model),
                filtered_tools,
                hooks.clone(),
            );
            if let Some(sec) = &security {
                agent = agent.with_security(sec.clone());
            }
            if let Some(store) = &storage {
                agent = agent.with_storage(Arc::clone(store));
            }
            Ok(Arc::new(agent))
        });
        Self {
            agents: Arc::new(ArcSwap::from_pointee(BTreeMap::new())),
            skills: skills_slot,
            builder,
            from_files: Arc::default(),
        }
    }

    /// Atomically upserts an `Agent` built from `spec` without blocking readers.
    pub fn upsert_spec(&self, spec: AgentSpec) -> Result<AgentSpec, RagoError> {
        spec.validate()?;
        let agent = (self.builder)(&spec)?;
        self.upsert_agent(spec.clone(), agent);
        Ok(spec)
    }

    /// Atomically inserts a pre-built `Agent` into the `ArcSwap` map.
    pub fn upsert_agent(&self, spec: AgentSpec, agent: Arc<Agent>) {
        let entry = RegisteredAgent { spec, agent };
        self.agents.rcu(|current| {
            let mut next = (**current).clone();
            next.insert(entry.spec.id.clone(), entry.clone());
            next
        });
    }

    /// Removes an agent and returns whether it was registered (#135). Runs in progress keep their
    /// own handle and finish normally. An agent whose spec file is still in the watched directory
    /// comes back with the next reload.
    pub fn remove(&self, agent_id: &str) -> bool {
        self.agents
            .rcu(|current| {
                let mut next = (**current).clone();
                next.remove(agent_id);
                next
            })
            .contains_key(agent_id)
    }

    pub fn get(&self, agent_id: &str) -> Option<RegisteredAgent> {
        self.agents.load().get(agent_id).cloned()
    }

    pub fn list_specs(&self) -> Vec<AgentSpec> {
        self.agents
            .load()
            .values()
            .map(|r| r.spec.clone())
            .collect()
    }

    /// Loads all `*.yaml`, `*.yml`, and `*.json` `AgentSpec` files from `dir` and atomically swaps
    /// them into the live registry (zero-downtime hot reload). Agents that an earlier call loaded
    /// from `dir` and whose file is gone are removed (#135).
    pub fn reload_from_dir(&self, dir: impl AsRef<Path>) -> Result<usize, RagoError> {
        let dir = dir.as_ref();
        if !dir.exists() {
            return Ok(0);
        }
        let entries = std::fs::read_dir(dir).map_err(|e| {
            RagoError::InvalidSpec(format!(
                "failed reading agent spec dir '{}': {e}",
                dir.display()
            ))
        })?;

        let mut loaded: Vec<RegisteredAgent> = Vec::new();

        for entry_res in entries {
            let entry = entry_res.map_err(|e| RagoError::InvalidSpec(e.to_string()))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let spec = match ext.as_str() {
                "yaml" | "yml" => AgentSpec::from_yaml_file(&path)?,
                "json" => {
                    let raw = std::fs::read_to_string(&path).map_err(|e| {
                        RagoError::InvalidSpec(format!("failed reading {}: {e}", path.display()))
                    })?;
                    AgentSpec::from_json_str(&raw)?
                }
                _ => continue,
            };
            let agent = (self.builder)(&spec)?;
            loaded.push(RegisteredAgent { spec, agent });
        }

        let ids: BTreeSet<String> = loaded.iter().map(|r| r.spec.id.clone()).collect();
        let gone: Vec<String> = {
            let mut from_files = self
                .from_files
                .lock()
                .map_err(|_| RagoError::Internal("agent registry lock poisoned".to_string()))?;
            let before = from_files
                .insert(dir.to_path_buf(), ids.clone())
                .unwrap_or_default();
            before.difference(&ids).cloned().collect()
        };
        self.agents.rcu(|current| {
            let mut next = (**current).clone();
            for id in &gone {
                next.remove(id);
            }
            for entry in &loaded {
                next.insert(entry.spec.id.clone(), entry.clone());
            }
            next
        });
        Ok(loaded.len())
    }

    /// Starts a filesystem watcher (`notify`) on `dir` that automatically triggers `reload_from_dir`
    /// whenever an agent spec YAML/JSON file is created or modified.
    /// Keep the returned `RecommendedWatcher` alive for the lifetime of the server.
    pub fn watch_dir(&self, dir: impl AsRef<Path>) -> Result<RecommendedWatcher, RagoError> {
        let watch_path: PathBuf = dir.as_ref().to_path_buf();
        let registry = self.clone();
        let dir_for_cb = watch_path.clone();

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if res.is_ok()
                && let Err(err) = registry.reload_from_dir(&dir_for_cb)
            {
                tracing::warn!(error = %err, "hot-reload of agent specs failed");
            }
        })
        .map_err(|e| RagoError::Internal(format!("failed creating spec watcher: {e}")))?;

        watcher
            .watch(&watch_path, RecursiveMode::NonRecursive)
            .map_err(|e| RagoError::Internal(format!("failed watching spec dir: {e}")))?;
        Ok(watcher)
    }
}
