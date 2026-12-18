use async_trait::async_trait;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use rago_core::{DataClassification, Principal, RagoError};
use serde::{Deserialize, Serialize};

/// Vietnam VNeID electronic identity assurance levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VNeIdLevel {
    Level1 = 1,
    Level2 = 2,
}

/// Verified identity claims returned by a VNeID identity provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VNeIdClaims {
    /// Anonymized subject hash (never stores plaintext CCCD in downstream logs).
    pub anonymized_subject_id: String,
    pub assurance_level: VNeIdLevel,
    pub full_name: Option<String>,
    pub tenant_id: String,
}

/// Extensible hook for verifying VNeID Level 1/2 identity tokens and mapping them to `Principal`.
#[async_trait]
pub trait VNeIdIdentityHook: Send + Sync {
    async fn verify_token(&self, id_token: &str) -> Result<VNeIdClaims, RagoError>;

    async fn resolve_principal(&self, id_token: &str) -> Result<Principal, RagoError> {
        let claims = self.verify_token(id_token).await?;
        let (role, clearance) = match claims.assurance_level {
            VNeIdLevel::Level1 => ("vneid_level1", DataClassification::Level1Public),
            VNeIdLevel::Level2 => ("vneid_level2", DataClassification::Level2Internal),
        };
        Ok(Principal {
            subject_id: claims.anonymized_subject_id,
            tenant_id: claims.tenant_id,
            roles: vec!["citizen".to_string(), role.to_string()],
            department_ids: Vec::new(),
            clearance_level: clearance,
        })
    }
}

#[derive(Debug, Clone)]
pub struct VNeIdConfig {
    pub issuer: String,
    pub audience: String,
    pub default_tenant_id: String,
    pub min_level: VNeIdLevel,
    pub algorithm: Algorithm,
}

#[derive(Debug, Deserialize)]
struct RawVNeIdJwtClaims {
    pub sub: String,
    #[serde(default)]
    pub cccd: Option<String>,
    #[serde(default = "default_level_num")]
    pub vneid_level: u8,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[allow(dead_code)]
    pub exp: usize,
}

fn default_level_num() -> u8 {
    1
}

/// JWT/OIDC verifier implementing `VNeIdIdentityHook` with automatic `blake3` anonymization
/// of raw citizen CCCD identifiers.
#[derive(Clone)]
pub struct JwtVNeIdVerifier {
    config: VNeIdConfig,
    decoding_key: DecodingKey,
}

impl JwtVNeIdVerifier {
    pub fn from_hs256_secret(config: VNeIdConfig, secret: &[u8]) -> Result<Self, RagoError> {
        let decoding_key = DecodingKey::from_secret(secret)
            .map_err(|e| RagoError::InvalidSpec(format!("invalid VNeID HS256 secret: {e}")))?;
        Ok(Self {
            config,
            decoding_key,
        })
    }
}

#[async_trait]
impl VNeIdIdentityHook for JwtVNeIdVerifier {
    async fn verify_token(&self, id_token: &str) -> Result<VNeIdClaims, RagoError> {
        let mut validation = Validation::new(self.config.algorithm);
        validation.set_issuer(&[&self.config.issuer]);
        validation.set_audience(&[&self.config.audience]);

        let data = decode::<RawVNeIdJwtClaims>(id_token, &self.decoding_key, &validation)
            .map_err(|_| RagoError::PolicyDenied("VNeID token verification failed".to_string()))?;
        let raw = data.claims;

        let level = match raw.vneid_level {
            2 => VNeIdLevel::Level2,
            1 => VNeIdLevel::Level1,
            _ => {
                return Err(RagoError::PolicyDenied(
                    "unsupported VNeID assurance level".to_string(),
                ));
            }
        };
        if level < self.config.min_level {
            return Err(RagoError::PolicyDenied(format!(
                "VNeID assurance level {:?} is below required {:?}",
                level, self.config.min_level
            )));
        }

        let tenant_id = raw
            .tenant_id
            .unwrap_or_else(|| self.config.default_tenant_id.clone());
        let id_source = raw.cccd.as_deref().unwrap_or(&raw.sub);
        let anonymized = format!(
            "vneid_{}",
            blake3::hash(format!("{tenant_id}:{id_source}").as_bytes()).to_hex()
        );

        Ok(VNeIdClaims {
            anonymized_subject_id: anonymized,
            assurance_level: level,
            full_name: raw.name,
            tenant_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, Utc};
    use jsonwebtoken::{EncodingKey, Header, encode};
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn vneid_verifier_validates_level2_and_anonymizes_cccd() {
        let secret = b"vneid-test-signing-key-32-bytes!";
        let verifier = JwtVNeIdVerifier::from_hs256_secret(
            VNeIdConfig {
                issuer: "https://vneid.gov.vn".to_string(),
                audience: "dichvucong-portal".to_string(),
                default_tenant_id: "dvc-qg".to_string(),
                min_level: VNeIdLevel::Level2,
                algorithm: Algorithm::HS256,
            },
            secret,
        )
        .unwrap();

        let enc_key = EncodingKey::from_secret(secret).unwrap();
        let token = encode(
            &Header::new(Algorithm::HS256),
            &json!({
                "sub": "vneid-user-1",
                "cccd": "001095012345",
                "vneid_level": 2,
                "name": "Nguyễn Văn A",
                "iss": "https://vneid.gov.vn",
                "aud": "dichvucong-portal",
                "exp": (Utc::now() + Duration::hours(1)).timestamp() as usize
            }),
            &enc_key,
        )
        .unwrap();

        let principal = verifier.resolve_principal(&token).await.unwrap();
        assert!(principal.subject_id.starts_with("vneid_"));
        assert!(!principal.subject_id.contains("001095012345"));
        assert!(principal.roles.contains(&"vneid_level2".to_string()));
        assert_eq!(
            principal.clearance_level,
            DataClassification::Level2Internal
        );
    }
}
