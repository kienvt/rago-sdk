use std::collections::BTreeMap;

use axum::http::HeaderMap;
use rago_core::{DataClassification, Principal, RagoError};
use serde::{Deserialize, Serialize};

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
    pub api_keys: BTreeMap<String, ApiKeyPrincipal>,
    #[cfg(feature = "enterprise")]
    pub oidc: Option<rago_enterprise::OidcAuthenticator>,
}

impl ServerAuth {
    pub fn disabled() -> Self {
        Self::default()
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

    /// Resolves a `Principal` from HTTP headers (`Authorization: Bearer ...`, `X-Rago-Tenant-Id`,
    /// `X-Rago-Subject-Id`). Fails closed with `PolicyDenied` when `require_auth == true` and
    /// credentials are missing or invalid.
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

        let tenant_id = headers
            .get("x-rago-tenant-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("default")
            .to_string();
        let subject_id = headers
            .get("x-rago-subject-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("anonymous")
            .to_string();

        Ok(Principal {
            subject_id,
            tenant_id,
            roles: Vec::new(),
            department_ids: Vec::new(),
            clearance_level: DataClassification::Level1Public,
        })
    }
}
