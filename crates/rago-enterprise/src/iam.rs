use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use rago_core::{DataClassification, Principal, RagoError};
use serde::{Deserialize, Serialize};

/// OIDC JWT verification configuration.
#[derive(Debug, Clone)]
pub struct OidcConfig {
    pub issuer: String,
    pub audience: String,
    pub algorithm: Algorithm,
    pub default_tenant_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OidcClaims {
    pub sub: String,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub department_ids: Vec<String>,
    #[serde(default)]
    pub clearance_level: Option<u8>,
    #[allow(dead_code)]
    pub exp: usize,
    #[serde(default)]
    #[allow(dead_code)]
    pub iss: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub aud: Option<serde_json::Value>,
}

/// Validates OIDC JWTs and maps claims into `rago_core::Principal`.
#[derive(Clone)]
pub struct OidcAuthenticator {
    config: OidcConfig,
    decoding_key: DecodingKey,
}

impl OidcAuthenticator {
    pub fn from_hs256_secret(config: OidcConfig, secret: &[u8]) -> Result<Self, RagoError> {
        let decoding_key = DecodingKey::from_secret(secret)
            .map_err(|e| RagoError::InvalidSpec(format!("invalid OIDC HS256 secret: {e}")))?;
        Ok(Self {
            config,
            decoding_key,
        })
    }

    pub fn from_rsa_pem(config: OidcConfig, public_key_pem: &[u8]) -> Result<Self, RagoError> {
        let key = DecodingKey::from_rsa_pem(public_key_pem)
            .map_err(|e| RagoError::InvalidSpec(format!("invalid OIDC RSA public key: {e}")))?;
        Ok(Self {
            config,
            decoding_key: key,
        })
    }

    pub fn authenticate(&self, bearer_token: &str) -> Result<Principal, RagoError> {
        let mut validation = Validation::new(self.config.algorithm);
        validation.set_issuer(&[&self.config.issuer]);
        validation.set_audience(&[&self.config.audience]);

        let token_data = decode::<OidcClaims>(bearer_token, &self.decoding_key, &validation)
            .map_err(|_| RagoError::PolicyDenied("OIDC token verification failed".to_string()))?;

        let claims = token_data.claims;
        let clearance = claims
            .clearance_level
            .and_then(|v| DataClassification::try_from(v).ok())
            .unwrap_or(DataClassification::Level1Public);

        Ok(Principal {
            subject_id: claims.sub,
            tenant_id: claims
                .tenant_id
                .unwrap_or_else(|| self.config.default_tenant_id.clone()),
            roles: claims.roles,
            department_ids: claims.department_ids,
            clearance_level: clearance,
        })
    }
}

/// SAML 2.0 assertion validation configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SamlConfig {
    pub expected_issuer: String,
    pub default_tenant_id: String,
}

/// Parsed SAML 2.0 assertion attributes produced by a SAML IdP / SP middleware.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SamlAssertionInput {
    pub issuer: String,
    pub name_id: String,
    pub not_on_or_after: DateTime<Utc>,
    #[serde(default)]
    pub attributes: BTreeMap<String, Vec<String>>,
}

/// Validates SAML 2.0 assertion issuer + expiry and maps attributes to `Principal`.
#[derive(Debug, Clone)]
pub struct SamlAssertionMapper {
    config: SamlConfig,
}

impl SamlAssertionMapper {
    pub fn new(config: SamlConfig) -> Self {
        Self { config }
    }

    pub fn map_assertion(&self, assertion: &SamlAssertionInput) -> Result<Principal, RagoError> {
        if assertion.issuer != self.config.expected_issuer {
            return Err(RagoError::PolicyDenied(
                "SAML assertion issuer mismatch".to_string(),
            ));
        }
        if Utc::now() >= assertion.not_on_or_after {
            return Err(RagoError::PolicyDenied(
                "SAML assertion has expired".to_string(),
            ));
        }

        let tenant_id = assertion
            .attributes
            .get("tenant_id")
            .and_then(|v| v.first())
            .cloned()
            .unwrap_or_else(|| self.config.default_tenant_id.clone());
        let roles = assertion
            .attributes
            .get("roles")
            .cloned()
            .unwrap_or_default();
        let department_ids = assertion
            .attributes
            .get("departments")
            .cloned()
            .unwrap_or_default();
        let clearance = assertion
            .attributes
            .get("clearance_level")
            .and_then(|v| v.first())
            .and_then(|s| s.parse::<u8>().ok())
            .and_then(|n| DataClassification::try_from(n).ok())
            .unwrap_or(DataClassification::Level1Public);

        Ok(Principal {
            subject_id: assertion.name_id.clone(),
            tenant_id,
            roles,
            department_ids,
            clearance_level: clearance,
        })
    }
}

/// Rule mapping an Active Directory / LDAP distinguished group name (`CN=...`) to Rago permissions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LdapMappingRule {
    pub group_dn: String,
    #[serde(default)]
    pub grant_roles: Vec<String>,
    #[serde(default)]
    pub grant_departments: Vec<String>,
    #[serde(default)]
    pub clearance_level: DataClassification,
}

/// Maps LDAP/AD user DN + `memberOf` group DNs into a `rago_core::Principal`.
#[derive(Debug, Clone, Default)]
pub struct LdapGroupMapper {
    rules: Vec<LdapMappingRule>,
}

impl LdapGroupMapper {
    pub fn new(rules: Vec<LdapMappingRule>) -> Self {
        Self { rules }
    }

    pub fn resolve_principal(
        &self,
        tenant_id: &str,
        subject_id: &str,
        member_of_dns: &[String],
    ) -> Principal {
        let mut roles = BTreeSet::new();
        let mut departments = BTreeSet::new();
        let mut clearance = DataClassification::Level1Public;

        for group in member_of_dns {
            for rule in &self.rules {
                if group.eq_ignore_ascii_case(&rule.group_dn) {
                    for r in &rule.grant_roles {
                        roles.insert(r.clone());
                    }
                    for d in &rule.grant_departments {
                        departments.insert(d.clone());
                    }
                    if rule.clearance_level > clearance {
                        clearance = rule.clearance_level;
                    }
                }
            }
        }

        Principal {
            subject_id: subject_id.to_string(),
            tenant_id: tenant_id.to_string(),
            roles: roles.into_iter().collect(),
            department_ids: departments.into_iter().collect(),
            clearance_level: clearance,
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use jsonwebtoken::{EncodingKey, Header, encode};

    use super::*;

    #[test]
    fn oidc_authenticator_verifies_jwt_and_rejects_wrong_secret() {
        let secret = b"super-secret-oidc-test-key-32-bytes!";
        let cfg = OidcConfig {
            issuer: "https://idp.corp.vn".to_string(),
            audience: "rago-platform".to_string(),
            algorithm: Algorithm::HS256,
            default_tenant_id: "default".to_string(),
        };
        let auth = OidcAuthenticator::from_hs256_secret(cfg, secret).unwrap();

        let claims = serde_json::json!({
            "sub": "user-42",
            "tenant_id": "ministry-a",
            "roles": ["analyst", "security_officer"],
            "department_ids": ["dept-finance"],
            "clearance_level": 3,
            "iss": "https://idp.corp.vn",
            "aud": "rago-platform",
            "exp": (Utc::now() + Duration::hours(1)).timestamp() as usize,
        });
        let enc_key = EncodingKey::from_secret(secret).unwrap();
        let token = encode(&Header::new(Algorithm::HS256), &claims, &enc_key).unwrap();

        let principal = auth.authenticate(&token).unwrap();
        assert_eq!(principal.subject_id, "user-42");
        assert_eq!(principal.tenant_id, "ministry-a");
        assert_eq!(
            principal.clearance_level,
            DataClassification::Level3Confidential
        );

        let wrong_auth = OidcAuthenticator::from_hs256_secret(
            OidcConfig {
                issuer: "https://idp.corp.vn".to_string(),
                audience: "rago-platform".to_string(),
                algorithm: Algorithm::HS256,
                default_tenant_id: "default".to_string(),
            },
            b"wrong-secret-key-32-bytes-long!!",
        )
        .unwrap();
        assert!(wrong_auth.authenticate(&token).is_err());
    }

    #[test]
    fn saml_and_ldap_mappers_produce_expected_principals() {
        let saml = SamlAssertionMapper::new(SamlConfig {
            expected_issuer: "https://adfs.corp.vn".to_string(),
            default_tenant_id: "corp".to_string(),
        });
        let mut attrs = BTreeMap::new();
        attrs.insert("tenant_id".to_string(), vec!["corp-vn".to_string()]);
        attrs.insert("roles".to_string(), vec!["manager".to_string()]);
        attrs.insert("departments".to_string(), vec!["legal".to_string()]);
        attrs.insert("clearance_level".to_string(), vec!["4".to_string()]);

        let p = saml
            .map_assertion(&SamlAssertionInput {
                issuer: "https://adfs.corp.vn".to_string(),
                name_id: "nguyen.van.a@corp.vn".to_string(),
                not_on_or_after: Utc::now() + Duration::minutes(10),
                attributes: attrs,
            })
            .unwrap();
        assert_eq!(p.clearance_level, DataClassification::Level4Secret);
        assert_eq!(p.department_ids, vec!["legal".to_string()]);

        let ldap = LdapGroupMapper::new(vec![LdapMappingRule {
            group_dn: "CN=SecOps,OU=Groups,DC=corp,DC=vn".to_string(),
            grant_roles: vec!["security_officer".to_string()],
            grant_departments: vec!["infosec".to_string()],
            clearance_level: DataClassification::Level4Secret,
        }]);
        let lp = ldap.resolve_principal(
            "corp-vn",
            "sec01",
            &["cn=secops,ou=groups,dc=corp,dc=vn".to_string()],
        );
        assert_eq!(lp.roles, vec!["security_officer".to_string()]);
        assert_eq!(lp.clearance_level, DataClassification::Level4Secret);
    }
}
