use std::sync::Arc;

use rago_agent::ToolRegistry;
use rago_core::{HookRegistry, NoOpAuditExporter};
use rago_provider::ProviderRegistry;
use rago_security::{AuditSink, PolicyGate, SecurityGuard};
use rago_server::{
    AgentRegistry, AppState, PlatformConfig, ServerAuth, build_router, init_telemetry,
};
use rago_storage::SqliteStore;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config_path = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("RAGO_PLATFORM_CONFIG").ok());

    let platform_cfg = match config_path {
        Some(path) => PlatformConfig::from_toml_file(path)?,
        None => PlatformConfig::default(),
    };

    // Fail-closed startup validation: refuses to boot when require_auth=true without credentials.
    let server_auth = ServerAuth::from_server_config(&platform_cfg.server)?;

    let _telemetry_guard = init_telemetry(&platform_cfg.telemetry)?;

    let db_url = std::env::var("RAGO_SQLITE_URL").unwrap_or_else(|_| "sqlite::memory:".to_string());
    let storage = Arc::new(SqliteStore::connect(&db_url).await?);

    // Wire PolicyGate + AuditSink + CircuitBreaker into every agent built by the server.
    let policy_gate = match &platform_cfg.server.policy_file {
        Some(path) => PolicyGate::from_toml_file(path)?,
        None => PolicyGate::allow_all(),
    };
    let audit_sink = AuditSink::new(Some(storage.clone()), Arc::new(NoOpAuditExporter));
    let security_guard = SecurityGuard::new(policy_gate, audit_sink);

    let providers = ProviderRegistry::new();
    let registry = AgentRegistry::with_factory(
        providers,
        ToolRegistry::new(),
        HookRegistry::new(),
        Some(security_guard),
        Some(storage.clone()),
    );

    let _watcher = if let Some(dir) = &platform_cfg.server.agent_specs_dir {
        let count = registry.reload_from_dir(dir)?;
        tracing::info!(dir = %dir, count, "loaded agent specs");
        Some(registry.watch_dir(dir)?)
    } else {
        None
    };

    let state = AppState::new(registry, storage)
        .with_auth(server_auth)
        .with_profile(platform_cfg.server.profile.clone())
        .with_gateway_bridge(platform_cfg.gateways.clone());

    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(&platform_cfg.server.bind_addr).await?;
    tracing::info!(
        addr = %platform_cfg.server.bind_addr,
        profile = %platform_cfg.server.profile,
        require_auth = platform_cfg.server.require_auth,
        "rago-server listening"
    );
    axum::serve(listener, app).await?;
    Ok(())
}
