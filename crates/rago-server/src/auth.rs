use std::collections::BTreeMap;

use axum::http::HeaderMap;
use rago_core::{DataClassification, Principal, RagoError};
use serde::{Deserialize, Serialize};

use crate::config::ServerConfig;

/// Static API key principal record for multi-tenant server authentication.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKeyPrincipal {
    pub subject_id: String,
    pub tenant_id: String,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub department_ids: Vec<String>,
    #[serde(default)]
    pub clearance_level: DataClassification,
}

impl From<&ApiKeyPrincipal> for Principal {
    fn from(v: &ApiKeyPrincipal) -> Self {
        Self {
            subject_id: v.subject_id.clone(),
            tenant_id: v.tenant_id.clone(),
            roles: v.roles.clone(),
            department_ids: v.department_ids.clone(),
            clearance_level: v.clearance_level,
        }
    }
}

/// Multi-tenant authenticator supporting API keys and optional Enterprise OIDC JWT verification.
#[derive(Clone, Default)]
pub struct ServerAuth {
    pub require_auth: bool,
    /// When `require_auth == false`, whether unauthenticated `X-Rago-Tenant-Id` / `X-Rago-Subject-Id`
    /// headers are trusted. Defaults to `false` to prevent tenant spoofing.
    pub allow_unauthenticated_headers: bool,
    pub api_keys: BTreeMap<String, ApiKeyPrincipal>,
    #[cfg(feature = "enterprise")]
    pub oidc: Option<rago_enterprise::OidcAuthenticator>,
}

impl ServerAuth {
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn with_unauthenticated_headers(mut self, allow: bool) -> Self {
        self.allow_unauthenticated_headers = allow;
        self
    }

    pub fn with_api_key(mut self, token: impl Into<String>, principal: ApiKeyPrincipal) -> Self {
        self.require_auth = true;
        self.api_keys.insert(token.into(), principal);
        self
    }

    #[cfg(feature = "enterprise")]
    pub fn with_oidc(mut self, oidc: rago_enterprise::OidcAuthenticator) -> Self {
        self.require_auth = true;
        self.oidc = Some(oidc);
        self
    }

    /// Builds `ServerAuth` from `ServerConfig` (and optional `RAGO_API_KEYS` env var),
    /// failing closed if `require_auth == true` without any configured credentials.
    pub fn from_server_config(cfg: &ServerConfig) -> Result<Self, RagoError> {
        let mut auth = Self {
            require_auth: cfg.require_auth,
            allow_unauthenticated_headers: cfg.allow_unauthenticated_headers,
            api_keys: BTreeMap::new(),
            #[cfg(feature = "enterprise")]
            oidc: None,
        };

        for entry in &cfg.api_keys {
            let token = if let Some(env_name) = &entry.token_env {
                std::env::var(env_name).map_err(|_| {
                    RagoError::InvalidSpec(format!(
                        "missing API key environment variable '{env_name}'"
                    ))
                })?
            } else if let Some(raw) = &entry.token {
                raw.clone()
            } else {
                return Err(RagoError::InvalidSpec(
                    "server.api_keys entry must specify either 'token' or 'token_env'".to_string(),
                ));
            };
            if token.trim().is_empty() {
                return Err(RagoError::InvalidSpec(
                    "server.api_keys token must not be empty".to_string(),
                ));
            }
            auth.api_keys.insert(
                token,
                ApiKeyPrincipal {
                    subject_id: entry.subject_id.clone(),
                    tenant_id: entry.tenant_id.clone(),
                    roles: entry.roles.clone(),
                    department_ids: entry.department_ids.clone(),
                    clearance_level: entry.clearance_level,
                },
            );
        }

        // Also support `RAGO_API_KEYS="token1=tenant1:subject1[:role1,role2];..."`
        if let Ok(raw_env) = std::env::var("RAGO_API_KEYS") {
            for item in raw_env.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                let (token, meta) = item.split_once('=').ok_or_else(|| {
                    RagoError::InvalidSpec(
                        "invalid RAGO_API_KEYS format (expected token=tenant:subject[:roles])"
                            .to_string(),
                    )
                })?;
                let mut parts = meta.splitn(3, ':');
                let tenant_id = parts.next().unwrap_or_default().trim();
                let subject_id = parts.next().unwrap_or_default().trim();
                let roles: Vec<String> = parts
                    .next()
                    .map(|r| {
                        r.split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                if token.trim().is_empty() || tenant_id.is_empty() || subject_id.is_empty() {
                    return Err(RagoError::InvalidSpec(
                        "invalid RAGO_API_KEYS entry: token, tenant, and subject must be non-empty"
                            .to_string(),
                    ));
                }
                auth.api_keys.insert(
                    token.trim().to_string(),
                    ApiKeyPrincipal {
                        subject_id: subject_id.to_string(),
                        tenant_id: tenant_id.to_string(),
                        roles,
                        department_ids: Vec::new(),
                        clearance_level: DataClassification::Level1Public,
                    },
                );
            }
        }

        auth.validate_startup()?;
        Ok(auth)
    }

    /// Fail-closed startup guard: refuses to start when `require_auth == true` without credentials.
    pub fn validate_startup(&self) -> Result<(), RagoError> {
        if !self.require_auth {
            return Ok(());
        }
        #[cfg(feature = "enterprise")]
        let has_oidc = self.oidc.is_some();
        #[cfg(not(feature = "enterprise"))]
        let has_oidc = false;

        if self.api_keys.is_empty() && !has_oidc {
            return Err(RagoError::InvalidSpec(
                "require_auth = true but no API keys or OIDC authenticator configured (refusing to start fail-open)"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Resolves a `Principal` from HTTP headers (`Authorization: Bearer ...`, and optionally
    /// `X-Rago-Tenant-Id`/`X-Rago-Subject-Id` ONLY when `allow_unauthenticated_headers == true`).
    /// Fails closed with `PolicyDenied` when `require_auth == true` and credentials are missing or invalid.
    pub fn authenticate_headers(&self, headers: &HeaderMap) -> Result<Principal, RagoError> {
        let bearer = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|raw| raw.strip_prefix("Bearer "))
            .map(str::trim);

        if let Some(token) = bearer {
            if let Some(record) = self.api_keys.get(token) {
                return Ok(Principal::from(record));
            }
            #[cfg(feature = "enterprise")]
            if let Some(oidc) = &self.oidc {
                return oidc.authenticate(token);
            }
            return Err(RagoError::PolicyDenied(
                "invalid bearer credentials".to_string(),
            ));
        }

        if self.require_auth {
            return Err(RagoError::PolicyDenied(
                "missing Authorization Bearer token".to_string(),
            ));
        }

        let (tenant_id, subject_id) = if self.allow_unauthenticated_headers {
            let t = headers
                .get("x-rago-tenant-id")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("default")
                .to_string();
            let s = headers
                .get("x-rago-subject-id")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("anonymous")
                .to_string();
            (t, s)
        } else {
            ("default".to_string(), "anonymous".to_string())
        };

        Ok(Principal {
            subject_id,
            tenant_id,
            roles: Vec::new(),
            department_ids: Vec::new(),
            clearance_level: DataClassification::Level1Public,
        })
    }
}

/// Pluggable server-level authorization hook for `rago-server` (S20, S24).
///
/// The SDK ships with a safe-by-default [`OwnerOrAdminAuthorizer`] enforcing basic
/// infrastructure ownership (`subject_id == owner` or configured admin roles), while
/// applications with richer domain RBAC/ABAC can supply their own implementation via
/// `AppState::with_authorizer(...)`.
pub trait ServerAuthorizer: Send + Sync {
    /// Whether `principal` may execute `DELETE /v1/subjects/{target_subject_id}` within their tenant.
    fn can_erase_subject(&self, principal: &Principal, target_subject_id: &str) -> bool;

    /// Whether `principal` may read/stream a run owned by `owner_subject_id` within their tenant.
    fn can_access_run(&self, principal: &Principal, owner_subject_id: Option<&str>) -> bool;

    /// Whether `principal` may cancel a run owned by `owner_subject_id` within their tenant.
    fn can_cancel_run(&self, principal: &Principal, owner_subject_id: Option<&str>) -> bool {
        self.can_access_run(principal, owner_subject_id)
    }

    /// Whether `principal` may register or overwrite shared `AgentSpec` definitions via `POST /v1/agents` (S28).
    /// Defaults to admin-only (`OwnerOrAdminAuthorizer`), while allowing custom RBAC overrides.
    fn can_manage_agents(&self, principal: &Principal) -> bool {
        principal.roles.iter().any(|r| r == "admin")
    }
}

/// Default safe-by-default authorizer: permits the owning subject or any principal holding
/// a configured admin role (defaults to `["admin"]`).
#[derive(Debug, Clone)]
pub struct OwnerOrAdminAuthorizer {
    pub admin_roles: Vec<String>,
}

impl Default for OwnerOrAdminAuthorizer {
    fn default() -> Self {
        Self {
            admin_roles: vec!["admin".to_string()],
        }
    }
}

impl OwnerOrAdminAuthorizer {
    pub fn with_admin_roles(admin_roles: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            admin_roles: admin_roles.into_iter().map(Into::into).collect(),
        }
    }

    fn is_admin(&self, principal: &Principal) -> bool {
        principal
            .roles
            .iter()
            .any(|r| self.admin_roles.iter().any(|a| a == r))
    }
}

impl ServerAuthorizer for OwnerOrAdminAuthorizer {
    fn can_erase_subject(&self, principal: &Principal, target_subject_id: &str) -> bool {
        principal.subject_id == target_subject_id || self.is_admin(principal)
    }

    fn can_access_run(&self, principal: &Principal, owner_subject_id: Option<&str>) -> bool {
        if self.is_admin(principal) {
            return true;
        }
        match owner_subject_id {
            Some(owner) => owner == principal.subject_id,
            None => true,
        }
    }

    fn can_manage_agents(&self, principal: &Principal) -> bool {
        self.is_admin(principal)
    }
}
